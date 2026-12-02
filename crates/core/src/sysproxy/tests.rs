use std::sync::atomic::AtomicUsize;
use std::time::SystemTime;

use cg_config::settings::CoreChannel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::sleep;

use super::*;
use crate::core::manager::{RunMode, ServiceHealth};

/// 假的系统设置：记录写入次数，可以模拟写入失败和其他程序的修改
struct FakeProxy {
    backend: ProxyBackend,
    current: Mutex<OsProxyState>,
    writes: AtomicUsize,
    fail: AtomicBool,
}

impl FakeProxy {
    fn new(backend: ProxyBackend, current: OsProxyState) -> Arc<Self> {
        Arc::new(Self {
            backend,
            current: Mutex::new(current),
            writes: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        })
    }

    fn current(&self) -> OsProxyState {
        self.current.lock().clone()
    }

    /// 其他程序修改了系统设置
    fn set(&self, state: OsProxyState) {
        *self.current.lock() = state;
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl SystemProxy for FakeProxy {
    fn backend(&self) -> ProxyBackend {
        self.backend
    }

    fn read(&self) -> io::Result<OsProxyState> {
        Ok(self.current())
    }

    fn write(&self, state: &OsProxyState) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.set(state.clone());
        Ok(())
    }
}

/// 接管前用户自己的代理
fn corporate() -> OsProxyState {
    OsProxyState {
        manual: true,
        server: "proxy.corp.example:3128".into(),
        bypass: vec!["intranet.example".into()],
        ..OsProxyState::default()
    }
}

fn other() -> OsProxyState {
    OsProxyState::manual("other.example:8080".into(), Vec::new())
}

fn ours(port: u16, mixed: bool) -> OsProxyState {
    OsProxyState::manual(os::manual_server("127.0.0.1", port, mixed), os::bypass_list(&[], true))
}

fn run_state(core: CoreState) -> Arc<RunState> {
    Arc::new(RunState {
        core,
        service: ServiceHealth::Unknown,
        service_version: None,
        is_elevated: false,
        tun_capable: false,
        controller: cg_mihomo::Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
        core_version: None,
        core_path: None,
        channel: CoreChannel::Stable,
    })
}

fn running() -> CoreState {
    CoreState::Running { mode: RunMode::Sidecar, pid: None, version: "test".into(), since: SystemTime::now() }
}

fn runtime_config(text: &str) -> Arc<RuntimeConfig> {
    Arc::new(RuntimeConfig {
        yaml: text.into(),
        config: cg_config::yaml::parse_mapping(text).unwrap(),
        exists_keys: Default::default(),
        chain_logs: Default::default(),
        discarded_keys: Vec::new(),
        warnings: Vec::new(),
        dns_override: cg_config::enhance::DnsOverrideState::Disabled,
        profile_uid: None,
        generated_at: SystemTime::now(),
        fingerprint: String::new(),
        tun_forced_off: false,
    })
}

struct Harness {
    proxy: Arc<FakeProxy>,
    settings: Arc<ConfigStore<AppSettings>>,
    state: Arc<ConfigStore<AppState>>,
    core: watch::Sender<Arc<RunState>>,
    config: watch::Sender<Option<Arc<RuntimeConfig>>>,
    events_tx: broadcast::Sender<CoreEvent>,
    events: broadcast::Receiver<CoreEvent>,
    _tmp: tempfile::TempDir,
}

impl Harness {
    /// 系统代理开关已打开，内核停止
    async fn new(proxy: Arc<FakeProxy>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let settings = Arc::new(ConfigStore::load(tmp.path().join("settings.yaml")).0);
        let state = Arc::new(ConfigStore::load(tmp.path().join("state.yaml")).0);
        let (events_tx, events) = broadcast::channel(16);
        let h = Self {
            proxy,
            settings,
            state,
            core: watch::Sender::new(run_state(CoreState::Stopped)),
            config: watch::Sender::new(None),
            events_tx,
            events,
            _tmp: tmp,
        };
        h.configure(|sp| sp.enable = true).await;
        h
    }

    /// 启动服务，等它完成启动自检
    async fn start(&self) -> SysProxyService {
        let proxy: Arc<dyn SystemProxy> = self.proxy.clone();
        let service = SysProxyService::spawn(
            &Handle::current(),
            SysProxyDeps {
                detect: Box::new(move || proxy),
                settings: self.settings.clone(),
                state: self.state.clone(),
                core: self.core.subscribe(),
                config: self.config.subscribe(),
                events: self.events_tx.clone(),
            },
        );
        service.status().wait_for(|s| s.backend.is_some()).await.unwrap();
        service
    }

    async fn configure(&self, f: impl FnOnce(&mut SysProxySettings)) {
        self.settings.update(|s| f(&mut s.system_proxy)).await.unwrap();
    }

    fn set_core(&self, core: CoreState) {
        self.core.send_replace(run_state(core));
    }

    fn set_config(&self, text: &str) {
        self.config.send_replace(Some(runtime_config(text)));
    }

    /// 内核以 mixed 端口 7897 运行
    async fn run_core(&self, service: &SysProxyService) {
        self.set_config("mixed-port: 7897\n");
        self.set_core(running());
        service.sync().await.unwrap();
    }

    fn record(&self) -> Option<SysProxyRecord> {
        self.state.get().sysproxy.clone()
    }

    fn notices(&mut self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let CoreEvent::Notice(notice) = event {
                keys.push(notice.key);
            }
        }
        keys
    }
}

#[tokio::test]
async fn follows_the_core() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, corporate())).await;
    let service = h.start().await;
    service.sync().await.unwrap();
    assert_eq!((h.proxy.writes(), h.record()), (0, None));

    h.run_core(&service).await;
    assert_eq!(h.proxy.current(), ours(7897, true));
    assert_eq!(h.record().unwrap().prev, to_saved(&corporate()));
    assert_eq!(service.status().borrow().applied, Some(ours(7897, true)));
    service.sync().await.unwrap();
    assert_eq!(h.proxy.writes(), 1);

    // 重启内核期间保持不动
    h.set_core(CoreState::Stopping);
    service.sync().await.unwrap();
    h.set_core(CoreState::Starting { mode: RunMode::Sidecar });
    h.set_config("port: 7890\n");
    service.sync().await.unwrap();
    assert_eq!((h.proxy.writes(), h.proxy.current()), (1, ours(7897, true)));

    // 只有 http 端口时不写 socks；接管前的设置仍然是用户自己的
    h.set_core(running());
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), ours(7890, false));
    assert_eq!(h.record().unwrap().prev, to_saved(&corporate()));

    // 两个端口都关闭时恢复
    h.set_config("mode: rule\n");
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record()), (corporate(), None));
    assert!(service.status().borrow().no_port);

    h.set_config("mixed-port: 7897\nport: 7890\n");
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), ours(7897, true));
    assert!(!service.status().borrow().no_port);

    h.set_core(CoreState::Stopped);
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record()), (corporate(), None));
    assert_eq!(service.status().borrow().applied, None);
    assert_eq!(h.proxy.writes(), 5);
}

#[tokio::test]
async fn restores_when_disabled_or_failed() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::Kde, corporate())).await;
    let service = h.start().await;
    h.run_core(&service).await;

    h.configure(|sp| sp.enable = false).await;
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record()), (corporate(), None));

    h.configure(|sp| sp.enable = true).await;
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), ours(7897, true));
    h.set_core(CoreState::Failed { error: CoreError::internal("boom"), last_output: Vec::new() });
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record()), (corporate(), None));
}

#[tokio::test]
async fn previous_loopback_proxy_is_turned_off() {
    let leftover = OsProxyState { manual: true, server: "127.0.0.1:1080".into(), ..OsProxyState::default() };
    let h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, leftover.clone())).await;
    let service = h.start().await;
    h.run_core(&service).await;
    h.set_core(CoreState::Stopped);
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), OsProxyState { manual: false, ..leftover });
}

#[tokio::test]
async fn keeps_settings_changed_by_others() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, corporate())).await;
    let service = h.start().await;
    h.run_core(&service).await;
    h.proxy.set(other());
    h.set_core(CoreState::Stopped);
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record(), h.proxy.writes()), (other(), None, 1));
}

async fn fetch(url: &str) -> String {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_at(rest.find('/').unwrap());
    let mut stream = TcpStream::connect(host).await.unwrap();
    stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn pac_mode() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::WinInet, corporate())).await;
    let script = "function FindProxyForURL(url, host) { return \"PROXY 127.0.0.1:%mixed-port%\"; }";
    h.configure(|sp| {
        sp.pac = true;
        sp.pac_content = script.into();
    })
    .await;
    let service = h.start().await;
    h.run_core(&service).await;

    let applied = h.proxy.current();
    let port = h.state.get().pac_port.unwrap();
    assert!(applied.pac && !applied.manual, "{applied:?}");
    assert!(applied.pac_url.starts_with(&format!("http://127.0.0.1:{port}/pac?t=")), "{applied:?}");
    assert!(fetch(&applied.pac_url).await.ends_with("PROXY 127.0.0.1:7897\"; }"));

    // 端口变化时脚本和 URL 跟着变，服务端口不变
    h.set_config("mixed-port: 7898\n");
    service.sync().await.unwrap();
    let changed = h.proxy.current();
    assert_ne!(changed.pac_url, applied.pac_url);
    assert!(changed.pac_url.starts_with(&format!("http://127.0.0.1:{port}/pac?t=")), "{changed:?}");
    assert!(fetch(&changed.pac_url).await.ends_with("PROXY 127.0.0.1:7898\"; }"));

    // 内核重启期间系统设置还指向 PAC 服务，服务继续运行
    h.set_core(CoreState::Stopping);
    service.sync().await.unwrap();
    assert!(fetch(&changed.pac_url).await.starts_with("HTTP/1.1 200 "));

    // 恢复之后服务停止
    h.set_core(CoreState::Stopped);
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), corporate());
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());

    // 改回手动模式
    h.configure(|sp| sp.pac = false).await;
    h.run_core(&service).await;
    assert_eq!(h.proxy.current(), ours(7897, true));
}

#[tokio::test]
async fn checks_the_previous_run() {
    // 上次退出时没有恢复，系统设置还指向本应用
    let record = SysProxyRecord { prev: to_saved(&corporate()), applied: to_saved(&ours(7897, true)) };
    let leftover = async |os: OsProxyState, enable: bool, running: bool| {
        let h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, os)).await;
        h.configure(|sp| sp.enable = enable).await;
        let record = record.clone();
        h.state
            .update(move |s| {
                s.sysproxy = Some(record);
                s.running = running;
            })
            .await
            .unwrap();
        let service = h.start().await;
        (h, service)
    };

    // 内核即将启动：保持不动，内核就绪后也不重复写入
    let (h, service) = leftover(ours(7897, true), true, true).await;
    assert_eq!(h.record(), Some(record.clone()));
    h.set_core(CoreState::Starting { mode: RunMode::Sidecar });
    service.sync().await.unwrap();
    h.run_core(&service).await;
    assert_eq!((h.proxy.writes(), h.record()), (0, Some(record.clone())));

    // 上次停止了内核，或者开关已经关闭：恢复
    for (enable, running) in [(true, false), (false, true)] {
        let (h, _service) = leftover(ours(7897, true), enable, running).await;
        assert_eq!((h.proxy.current(), h.record(), h.proxy.writes()), (corporate(), None, 1));
    }

    // 系统设置已经被改掉：只清除记录
    let (h, _service) = leftover(other(), true, true).await;
    assert_eq!((h.proxy.current(), h.record(), h.proxy.writes()), (other(), None, 0));
}

#[tokio::test(start_paused = true)]
async fn guard_rewrites_until_contended() {
    let mut h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, corporate())).await;
    h.configure(|sp| {
        sp.guard = true;
        sp.guard_interval = 10;
    })
    .await;
    let service = h.start().await;
    h.run_core(&service).await;
    let want = ours(7897, true);

    // 每 10 秒检查一次，被改掉就写回
    for _ in 0..TAMPER_LIMIT {
        h.proxy.set(other());
        sleep(Duration::from_secs(10)).await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(h.proxy.current(), want);
    }
    assert_eq!(h.proxy.writes(), 1 + TAMPER_LIMIT);

    // 1 分钟内超过 5 次，暂停守护
    h.proxy.set(other());
    sleep(Duration::from_secs(10)).await;
    assert_eq!(h.proxy.current(), other());
    assert!(service.status().borrow().guard_paused);
    assert_eq!(h.notices(), ["notice.sysproxy_contended"]);
    sleep(Duration::from_secs(60)).await;
    assert_eq!(h.proxy.current(), other());

    // 重新开始守护，立即检查
    service.resume_guard().await.unwrap();
    assert!(!service.status().borrow().guard_paused);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(h.proxy.current(), want);
}

#[tokio::test(start_paused = true)]
async fn guard_ignores_equivalent_settings() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::Kde, corporate())).await;
    h.configure(|sp| sp.guard = true).await;
    let service = h.start().await;
    h.run_core(&service).await;
    // 读回来的写法不同（大小写、顺序），内容相同
    let mut reordered = h.proxy.current();
    reordered.server = reordered.server.to_uppercase();
    reordered.bypass.reverse();
    h.proxy.set(reordered.clone());
    sleep(Duration::from_secs(120)).await;
    assert_eq!((h.proxy.current(), h.proxy.writes()), (reordered, 1));
}

#[tokio::test]
async fn stop_hook() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, corporate())).await;
    let service = h.start().await;
    h.run_core(&service).await;

    service.before_stop(StopReason::Restart).await;
    assert_eq!(h.proxy.current(), ours(7897, true));
    service.before_stop(StopReason::User).await;
    assert_eq!((h.proxy.current(), h.record()), (corporate(), None));

    // 应用退出之后不再接管
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), ours(7897, true));
    service.before_stop(StopReason::AppExit).await;
    assert_eq!(h.proxy.current(), corporate());
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.record(), h.proxy.writes()), (corporate(), None, 4));
}

#[tokio::test]
async fn emergency_restore() {
    let h = Harness::new(FakeProxy::new(ProxyBackend::WinInet, corporate())).await;
    let service = h.start().await;
    h.run_core(&service).await;

    service.restore_blocking().unwrap();
    assert_eq!(h.proxy.current(), corporate());
    // 不写 state.yaml
    assert!(h.record().is_some());
    service.sync().await.unwrap();
    assert_eq!((h.proxy.current(), h.proxy.writes()), (corporate(), 2));
}

#[tokio::test]
async fn write_failures() {
    let mut h = Harness::new(FakeProxy::new(ProxyBackend::Gnome, corporate())).await;
    h.proxy.fail.store(true, Ordering::SeqCst);
    let service = h.start().await;
    h.set_config("mixed-port: 7897\n");
    h.set_core(running());
    let err = service.sync().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::SystemProxy);
    // 写入失败时不留记录；内核状态变化触发的失败通知一次
    assert_eq!(h.record(), None);
    assert_eq!(h.notices(), ["notice.sysproxy_failed"]);
    assert!(service.status().borrow().error.is_some());

    h.proxy.fail.store(false, Ordering::SeqCst);
    service.sync().await.unwrap();
    assert_eq!(h.proxy.current(), ours(7897, true));
    assert_eq!(service.status().borrow().error, None);
}

#[tokio::test]
async fn unsupported_desktop() {
    let mut h = Harness::new(FakeProxy::new(ProxyBackend::Unsupported, OsProxyState::default())).await;
    let service = h.start().await;
    h.set_config("mixed-port: 7897\n");
    h.set_core(running());
    assert_eq!(service.sync().await.unwrap_err().kind, ErrorKind::Unsupported);
    assert_eq!(h.proxy.writes(), 0);
    assert_eq!(h.notices(), ["notice.sysproxy_failed"]);
    assert_eq!(service.status().borrow().backend, Some(ProxyBackend::Unsupported));

    h.configure(|sp| sp.enable = false).await;
    service.sync().await.unwrap();
    assert_eq!(service.status().borrow().error, None);
}

#[test]
fn guard_counts_recent_tampers() {
    let start = Instant::now();
    let mut guard = Guard::default();
    for i in 0..TAMPER_LIMIT as u64 {
        assert!(!guard.tampered(start + Duration::from_secs(i * 20)));
    }
    // 只算最近 1 分钟内的：100 秒时窗口内只剩 60、80、100
    assert!(!guard.tampered(start + Duration::from_secs(100)));
    for i in 1..=2 {
        assert!(!guard.tampered(start + Duration::from_secs(100 + i)));
    }
    assert!(guard.tampered(start + Duration::from_secs(103)));
    assert!(guard.paused);
}
