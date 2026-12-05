//! 用真实的 mihomo 测试 CoreManager。设置 `CG_TEST_MIHOMO=<mihomo 路径>` 时运行，否则跳过。
//!
//! 配置不开任何入站端口，也不开 TUN，不会影响本机网络。

#![cfg(unix)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cg_config::enhance::DnsOverrideState;
use cg_config::{AppPaths, AppSettings, ConfigStore, Profiles};
use cg_core::ErrorKind;
use cg_core::controller::Controller;
use cg_core::core::locator::CoreLocator;
use cg_core::core::manager::{ApplyStrategy, CoreManager, CoreManagerDeps, CoreState, RunState, StopHook, StopReason};
use cg_core::core::output::CoreOutput;
use cg_core::core::validator::Validator;
use cg_core::events::CoreEvent;
use cg_core::proxies::{GLOBAL, ProxyDeps, ProxyService};
use cg_core::runtime::RuntimeConfig;
use cg_core::streams::{LinkState, StreamHub, StreamKind};
use cg_mihomo::{LogLevel, Traffic};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};

const BASE: &str = "mode: rule\nlog-level: info\nproxies: []\n\
                    proxy-groups: [{name: Select, type: select, proxies: [DIRECT, REJECT]}]\n\
                    rules: ['MATCH,Select']\n";

fn runtime(text: &str) -> Arc<RuntimeConfig> {
    let config = cg_config::yaml::parse_mapping(text).unwrap();
    Arc::new(RuntimeConfig {
        yaml: serde_yaml_ng::to_string(&config).unwrap(),
        config,
        exists_keys: Default::default(),
        chain_logs: Default::default(),
        discarded_keys: Vec::new(),
        warnings: Vec::new(),
        dns_override: DnsOverrideState::Disabled,
        profile_uid: None,
        generated_at: SystemTime::now(),
        fingerprint: String::new(),
        tun_forced_off: false,
    })
}

#[derive(Default)]
struct Hook(Mutex<Vec<StopReason>>);

impl StopHook for Hook {
    fn before_stop(&self, reason: StopReason) -> BoxFuture<'_, ()> {
        self.0.lock().push(reason);
        Box::pin(async {})
    }
}

async fn wait_state(rx: &mut watch::Receiver<Arc<RunState>>, what: &str, f: impl Fn(&CoreState) -> bool) -> CoreState {
    let result = tokio::time::timeout(Duration::from_secs(30), rx.wait_for(|s| f(&s.core))).await;
    match result.map(|state| state.unwrap().core.clone()) {
        Ok(core) => core,
        Err(_) => panic!("timed out waiting for {what}; state: {:?}", rx.borrow().core),
    }
}

async fn within<T>(what: &str, fut: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(10), fut).await {
        Ok(value) => value,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

fn pid(state: &CoreState) -> u32 {
    match state {
        CoreState::Running { pid, .. } => pid.unwrap(),
        other => panic!("not running: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_with_real_core() {
    let Some(binary) = std::env::var_os("CG_TEST_MIHOMO") else {
        eprintln!("CG_TEST_MIHOMO is not set, skipped");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::at(tmp.path().join("data"));
    paths.ensure().unwrap();
    let bundled = tmp.path().join("install");
    std::fs::create_dir_all(&bundled).unwrap();
    std::os::unix::fs::symlink(binary, bundled.join("maid-mihomo")).unwrap();

    let (settings, _) = ConfigStore::<AppSettings>::load(paths.settings_file());
    let settings = Arc::new(settings);
    let (profiles, _) = ConfigStore::<Profiles>::load(paths.profiles_file());
    let (events, mut event_rx) = broadcast::channel(16);
    let output = CoreOutput::new(None);
    let manager = CoreManager::spawn(
        &tokio::runtime::Handle::current(),
        CoreManagerDeps {
            paths: paths.clone(),
            settings: settings.clone(),
            profiles: Arc::new(profiles),
            locator: Arc::new(CoreLocator::new(paths.cores_dir(), vec![bundled])),
            validator: Arc::new(Validator::new(paths.mihomo_home(), paths.check_config_file())),
            controller: Controller::for_paths(&paths).unwrap(),
            output: output.clone(),
            events,
            is_elevated: false,
            service: None,
        },
    )
    .unwrap();
    let hook = Arc::new(Hook::default());
    manager.set_stop_hook(hook.clone());
    let mut state = manager.subscribe();

    // 没有配置时不能启动
    assert_eq!(manager.start().await.unwrap_err().kind, ErrorKind::CoreStartFailed);
    assert!(matches!(manager.state().core, CoreState::Failed { .. }));

    // Failed 状态下下发配置会重新启动；再次失败时配置照样记下，错误在状态里
    let invalid = runtime(&BASE.replace("[DIRECT, REJECT]", "[Missing]"));
    assert_eq!(manager.apply(invalid.clone()).await.unwrap().strategy, ApplyStrategy::Deferred);
    let failed = manager.state().core.clone();
    assert!(matches!(&failed, CoreState::Failed { error, .. } if error.kind == ErrorKind::ConfigInvalid), "{failed:?}");
    let report = manager.apply(runtime(BASE)).await.unwrap();
    assert_eq!(report.strategy, ApplyStrategy::Restart);
    let first = pid(&manager.state().core);
    assert!(manager.state().core_version.is_some());
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "rule");

    // 实时流
    let hub =
        StreamHub::new(&tokio::runtime::Handle::current(), Arc::new(manager.client().clone()), manager.subscribe());
    let mut traffic = hub.traffic();
    let mut link = hub.link(StreamKind::Traffic);
    let mut memory = hub.memory();
    let mut connections = hub.connections();
    let mut logs = hub.logs(LogLevel::Debug);
    within("traffic", traffic.changed()).await.unwrap();
    within("memory", memory.wait_for(|m| m.inuse > 0)).await.unwrap();
    within("connections", connections.changed()).await.unwrap();
    assert!(connections.borrow().active.is_empty());
    within("logs link", hub.link(StreamKind::Logs).wait_for(|l| *l == LinkState::Connected)).await.unwrap();

    // 代理组
    let (config, config_rx) = watch::channel(None);
    let selections = Arc::new(Mutex::new(Vec::new()));
    let recorded = selections.clone();
    let proxies = ProxyService::spawn(
        &tokio::runtime::Handle::current(),
        ProxyDeps {
            api: Arc::new(manager.client().clone()),
            core: manager.subscribe(),
            config: config_rx,
            settings: settings.clone(),
            record_selection: Box::new(move |g, n| recorded.lock().push(format!("{g}={n}"))),
        },
    );
    proxies.refresh().await.unwrap();
    let view = proxies.view();
    assert_eq!(view.visible_groups().map(|g| g.name()).collect::<Vec<_>>(), ["Select"]);
    let members: Vec<_> = view.group("Select").unwrap().members.iter().map(|m| m.name().to_owned()).collect();
    assert_eq!(members, ["DIRECT", "REJECT"]);
    proxies.select("Select", "REJECT").await.unwrap();
    assert_eq!(proxies.view().group("Select").unwrap().group.now.as_deref(), Some("REJECT"));
    assert_eq!(*selections.lock(), ["Select=REJECT"]);

    let report = manager.apply(runtime(&BASE.replace("mode: rule", "mode: global"))).await.unwrap();
    assert_eq!(report.strategy, ApplyStrategy::Patch);
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "global");
    let mut view = proxies.subscribe();
    config.send_replace(None);
    within("proxies refresh", view.wait_for(|v| v.visible_groups().any(|g| g.name() == GLOBAL))).await.unwrap();
    let on_disk = std::fs::read_to_string(paths.runtime_config_file()).unwrap();
    assert!(on_disk.contains("mode: global"), "{on_disk}");

    // 重载后恢复不了的选择不影响结果；选择 REJECT 之后重载，组被重建
    manager.client().select("Select", "REJECT").await.unwrap();
    let report = manager.apply(runtime(&BASE.replace("DIRECT, REJECT", "REJECT, DIRECT"))).await.unwrap();
    assert_eq!(report.strategy, ApplyStrategy::Reload);
    assert_eq!(pid(&manager.state().core), first);
    let batch = within("logs", logs.recv()).await.unwrap();
    assert!(!batch.entries.is_empty());

    // 无效配置：校验失败，内核继续用旧配置运行
    let e = manager.apply(invalid).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ConfigInvalid, "{e}");
    assert_eq!(pid(&manager.state().core), first);
    assert!(manager.client().proxies().await.unwrap().contains_key("Select"));

    // 意外退出：自动重启
    // SAFETY: 向测试启动的子进程发送信号
    unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };
    within("stream loss", link.wait_for(|l| *l != LinkState::Connected)).await.unwrap();
    wait_state(&mut state, "crash", |s| matches!(s, CoreState::Crashed { attempt: 1, .. })).await;
    let running = wait_state(&mut state, "recovery", |s| matches!(s, CoreState::Running { .. })).await;
    assert_ne!(pid(&running), first);
    within("stream recovery", link.wait_for(|l| *l == LinkState::Connected)).await.unwrap();
    traffic.borrow_and_update();
    within("traffic after recovery", traffic.changed()).await.unwrap();
    let mut seen = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        seen.push(event);
    }
    assert!(
        matches!(seen.as_slice(), [CoreEvent::CoreCrashed { attempt: 1, .. }, CoreEvent::CoreRecovered]),
        "{seen:?}"
    );
    assert!(output.tail().iter().any(|l| l.contains("RESTful API")), "{:?}", output.tail());

    manager.stop().await.unwrap();
    assert_eq!(manager.state().core, CoreState::Stopped);
    within("stream idle", link.wait_for(|l| *l == LinkState::Idle)).await.unwrap();
    within("proxies cleared", view.wait_for(|v| v.groups.is_empty())).await.unwrap();
    assert_eq!(*traffic.borrow(), Traffic::default());
    assert!(manager.client().version().await.is_err());
    // 停止状态下的配置只记录下来
    let report = manager.apply(runtime(BASE)).await.unwrap();
    assert_eq!(report.strategy, ApplyStrategy::Deferred);

    manager.restart().await.unwrap();
    assert!(manager.state().core.is_running());
    manager.shutdown().await;
    assert_eq!(manager.state().core, CoreState::Stopped);
    assert_eq!(*hook.0.lock(), [StopReason::Failure, StopReason::Failure, StopReason::User, StopReason::AppExit]);
    assert_eq!(manager.start().await.unwrap_err().kind, ErrorKind::Cancelled);
}
