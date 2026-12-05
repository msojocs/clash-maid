//! 经服务运行内核。设置 `CG_TEST_SERVICE=<clash-maid-service 路径>` 和 `CG_TEST_MIHOMO=<mihomo 路径>` 时运行，
//! 否则跳过。
//!
//! 服务以普通权限运行在临时目录里（`--root`），不安装到系统，也不提权；配置不开入站端口，也不开 TUN。

#![cfg(unix)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cg_config::enhance::DnsOverrideState;
use cg_config::settings::CoreChannel;
use cg_config::{AppPaths, AppSettings, ConfigStore, Profiles};
use cg_core::ErrorKind;
use cg_core::controller::Controller;
use cg_core::core::locator::CoreLocator;
use cg_core::core::manager::{
    ApplyStrategy, CoreManager, CoreManagerDeps, CoreState, RunMode, RunState, ServiceHealth,
};
use cg_core::core::output::CoreOutput;
use cg_core::core::service::ServiceClient;
use cg_core::core::service_admin::{Ran, ServiceAction, ServiceAdmin, ServiceFiles};
use cg_core::core::upgrade::{CoreUpdate, CoreUpgrader, Upgraded, UpgraderDeps};
use cg_core::core::validator::Validator;
use cg_core::events::CoreEvent;
use cg_core::runtime::RuntimeConfig;
use cg_mihomo::Endpoint;
use cg_service_ipc::RuntimeBundle;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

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

/// 测试结束（包括失败）时停止服务
struct Service {
    binary: PathBuf,
    root: PathBuf,
    child: Option<Child>,
}

impl Service {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.arg("--root").arg(&self.root).args(args).env("RUST_LOG", "warn");
        cmd
    }

    fn endpoint(&self) -> PathBuf {
        self.root.join("run/service.sock")
    }

    async fn run(&mut self) {
        let _ = std::fs::remove_file(self.endpoint());
        self.child = Some(self.command(&["run"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap());
        within("service socket", async {
            while !self.endpoint().exists() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }

    /// SIGTERM：服务停止内核后退出
    async fn terminate(&mut self) {
        let mut child = self.child.take().unwrap();
        // SAFETY: 向测试启动的子进程发送信号
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let status = tokio::task::spawn_blocking(move || child.wait()).await.unwrap().unwrap();
        assert!(status.success(), "{status}");
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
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

fn running(state: &CoreState) -> (RunMode, u32) {
    match state {
        CoreState::Running { mode, pid, .. } => (*mode, pid.unwrap()),
        other => panic!("not running: {other:?}"),
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: 只探测进程是否存在
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// 冒充内核的发行包：`-v` 报告 `version`，其他参数交给真正的内核；`works` 为 false 时直接失败
fn release_package(version: &str, real: &std::path::Path, works: bool) -> Vec<u8> {
    let run = if works { format!("exec '{}' \"$@\"", real.display()) } else { "exit 1".into() };
    let script =
        format!("#!/bin/sh\n[ \"$1\" = -v ] && {{ echo 'Mihomo Meta {version} linux amd64'; exit 0; }}\n{run}\n");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(script.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

/// 只在 127.0.0.1 上监听的发行页：任何 `.gz` 请求都返回 `package` 的当前内容
async fn serve_releases(package: Arc<Mutex<Vec<u8>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let package = package.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_owned();
                let (status, body) = if line.contains(".gz ") {
                    ("200 OK", package.lock().clone())
                } else {
                    ("404 Not Found", Vec::new())
                };
                let head = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_the_core_through_the_service() {
    let (Some(service), Some(binary)) = (std::env::var_os("CG_TEST_SERVICE"), std::env::var_os("CG_TEST_MIHOMO"))
    else {
        eprintln!("CG_TEST_SERVICE or CG_TEST_MIHOMO is not set, skipped");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let binary = PathBuf::from(binary);
    // SAFETY: 没有前置条件
    let uid = unsafe { libc::geteuid() }.to_string();
    let mut service = Service { binary: service.into(), root: tmp.path().join("service"), child: None };
    // 与应用里安装服务相同，只是不提权：文件先复制到暂存目录，服务从那里读取
    let admin = ServiceAdmin {
        program: service.binary.clone(),
        staging: Some(tmp.path().join("staging")),
        root: Some(service.root.clone()),
    };
    let files = ServiceFiles { core: Some((CoreChannel::Stable, binary.clone())), geo: None };
    assert_eq!(admin.run(ServiceAction::Install, files).await.unwrap(), Ran::Finished);
    assert!(!tmp.path().join("staging").exists());
    service.run().await;

    let paths = AppPaths::at(tmp.path().join("data"));
    paths.ensure().unwrap();
    let bundled = tmp.path().join("install");
    std::fs::create_dir_all(&bundled).unwrap();
    std::os::unix::fs::symlink(&binary, bundled.join("maid-mihomo")).unwrap();
    let (settings, _) = ConfigStore::<AppSettings>::load(paths.settings_file());
    let settings = Arc::new(settings);
    let (profiles, _) = ConfigStore::<Profiles>::load(paths.profiles_file());
    let (events, mut event_rx) = broadcast::channel(16);
    let output = CoreOutput::new(None);
    let locator = Arc::new(CoreLocator::new(paths.cores_dir(), vec![bundled]));
    let client = ServiceClient::new(service.endpoint().to_string_lossy());
    let manager = CoreManager::spawn(
        &tokio::runtime::Handle::current(),
        CoreManagerDeps {
            paths: paths.clone(),
            settings: settings.clone(),
            profiles: Arc::new(profiles),
            locator: locator.clone(),
            validator: Arc::new(Validator::new(paths.mihomo_home(), paths.check_config_file())),
            controller: Controller::for_paths(&paths).unwrap(),
            output: output.clone(),
            events,
            is_elevated: false,
            service: Some(client.clone()),
        },
    )
    .unwrap();
    let mut state = manager.subscribe();
    assert_eq!(manager.check_service().await, ServiceHealth::Ready);
    let ready = within("service state", state.wait_for(|s| s.service == ServiceHealth::Ready)).await.unwrap().clone();
    assert!(ready.tun_capable);
    assert!(ready.service_version.is_some());

    // 偏好服务模式（默认）：经服务启动，控制器是服务为当前用户分配的 socket
    assert_eq!(manager.apply(runtime(BASE)).await.unwrap().strategy, ApplyStrategy::Deferred);
    manager.start().await.unwrap();
    let (mode, first) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    let controller = service.root.join("run/owners").join(&uid).join("mihomo.sock");
    assert_eq!(manager.state().controller, Endpoint::Unix(controller));
    assert_eq!(manager.state().core_path, None);
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "rule");
    within("core output", async {
        while !output.tail().iter().any(|l| l.contains("RESTful API")) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;

    // 所有者无法经重新加载配置挪动控制器：mihomo 只在启动时创建控制器，用的是服务在命令行上指定的地址
    let moved = tmp.path().join("moved.sock");
    let config_yaml = format!("{BASE}external-controller-unix: {}\n", moved.display()).into_bytes();
    let staged = client.stage(RuntimeBundle { config_yaml, files: Vec::new() }).await.unwrap();
    manager.client().reload_configs(Path::new(&staged), true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!moved.exists());
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "rule");

    // Patch 经服务暂存，服务重启内核时用的是新配置
    let report = manager.apply(runtime(&BASE.replace("mode: rule", "mode: global"))).await.unwrap();
    assert_eq!(report.strategy, ApplyStrategy::Patch);
    let staged = std::fs::read_to_string(service.root.join("state/owners").join(&uid).join("config.yaml")).unwrap();
    assert!(staged.contains("mode: global"), "{staged}");
    let report =
        manager.apply(runtime(&BASE.replace("mode: rule", "mode: global").replace("DIRECT, REJECT", "REJECT, DIRECT")));
    assert_eq!(report.await.unwrap().strategy, ApplyStrategy::Reload);
    assert_eq!(running(&manager.state().core).1, first);
    let e = manager.apply(runtime(&BASE.replace("[DIRECT, REJECT]", "[Missing]"))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ConfigInvalid, "{e}");
    assert_eq!(running(&manager.state().core).1, first);

    // 内核意外退出：由服务重启
    // SAFETY: 向测试（经服务）启动的进程发送信号
    unsafe { libc::kill(first as libc::pid_t, libc::SIGKILL) };
    wait_state(&mut state, "crash", |s| matches!(s, CoreState::Crashed { attempt: 1, .. })).await;
    let recovered = wait_state(&mut state, "recovery", |s| s.is_running()).await;
    let (mode, second) = running(&recovered);
    assert_eq!(mode, RunMode::Service);
    assert_ne!(second, first);
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "global");
    let proxies = manager.client().proxies().await.unwrap();
    assert_eq!(proxies["Select"].all, ["REJECT", "DIRECT"]);

    // 服务停止：内核随之停止，回到直接运行
    service.terminate().await;
    assert!(!alive(second));
    let recovered =
        wait_state(&mut state, "fallback", |s| matches!(s, CoreState::Running { mode: RunMode::Sidecar, .. })).await;
    let (_, sidecar) = running(&recovered);
    assert_eq!(manager.state().service, ServiceHealth::NotInstalled);
    assert_eq!(manager.state().controller, *Controller::for_paths(&paths).unwrap().endpoint());
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "global");
    let mut seen = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        seen.push(event);
    }
    assert!(
        matches!(
            seen.as_slice(),
            [
                CoreEvent::CoreCrashed { attempt: 1, .. },
                CoreEvent::CoreRecovered,
                CoreEvent::CoreCrashed { attempt: 2, .. },
                CoreEvent::CoreRecovered
            ]
        ),
        "{seen:?}"
    );

    // 服务恢复后内核迁回服务
    service.run().await;
    assert_eq!(manager.check_service().await, ServiceHealth::Ready);
    let moved = wait_state(&mut state, "move to the service", |s| {
        matches!(s, CoreState::Running { mode: RunMode::Service, .. })
    })
    .await;
    let (_, third) = running(&moved);
    assert!(!alive(sidecar));
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "global");

    // 维护服务（例如修复）时服务停止：不算崩溃，立即改为直接运行，服务回来后再迁回
    let maintenance = manager.service_maintenance();
    service.terminate().await;
    assert!(!alive(third));
    let recovered =
        wait_state(&mut state, "maintenance", |s| matches!(s, CoreState::Running { mode: RunMode::Sidecar, .. })).await;
    let (_, sidecar) = running(&recovered);
    service.run().await;
    drop(maintenance);
    assert_eq!(manager.check_service().await, ServiceHealth::Ready);
    let moved =
        wait_state(&mut state, "move back", |s| matches!(s, CoreState::Running { mode: RunMode::Service, .. })).await;
    let (_, fourth) = running(&moved);
    assert!(!alive(sidecar));
    let seen: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
    assert!(seen.is_empty(), "{seen:?}");

    // 升级内核：服务登记的是另一个版本，新内核经 core install 交给服务（写到另一个文件），再经服务重启。
    // 冒充的内核最终运行的是真正的内核，控制器报告的还是原来的版本，所以看服务登记的版本
    let package = Arc::new(Mutex::new(release_package("v99.0.0", &binary, true)));
    let releases = serve_releases(package.clone()).await;
    let (_, config) = watch::channel(None);
    let upgrader = CoreUpgrader::new(UpgraderDeps {
        cores_dir: paths.cores_dir(),
        locator: locator.clone(),
        settings: settings.clone(),
        core: manager.clone(),
        config,
        service: Some(client.clone()),
        service_admin: Some(admin.clone()),
    })
    .with_releases(releases);
    let update = |latest: &str| CoreUpdate { channel: CoreChannel::Stable, current: None, latest: latest.into() };
    let token = CancellationToken::new();
    assert_eq!(upgrader.install(&update("v99.0.0"), &token).await.unwrap(), Upgraded::Done);
    let (mode, upgraded) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    assert!(!alive(fourth));
    assert_eq!(client.cores().await.unwrap(), [(CoreChannel::Stable, "v99.0.0".to_owned())]);
    assert!(service.root.join("cores/maid-mihomo-b").is_file());
    assert_eq!(locator.resolve(CoreChannel::Stable).await.unwrap().version, "v99.0.0");
    assert!(!tmp.path().join("staging").exists());
    assert_eq!(manager.client().configs().await.unwrap().mode.as_str(), "global");

    // 新内核启动失败：用户副本和服务里的内核都换回去（服务这边再授权一次），重新启动
    *package.lock() = release_package("v99.0.1", &binary, false);
    let e = upgrader.install(&update("v99.0.1"), &token).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::CoreUpgrade);
    assert!(e.detail.contains("previous one was restored"), "{e}");
    let (mode, restored) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    assert!(!alive(upgraded));
    assert_eq!(client.cores().await.unwrap(), [(CoreChannel::Stable, "v99.0.0".to_owned())]);
    assert_eq!(locator.resolve(CoreChannel::Stable).await.unwrap().version, "v99.0.0");

    // 服务里已经是这个版本（例如用户运行过手动命令）：只替换用户副本，不再授权
    let manifest = std::fs::read(service.root.join("cores/manifest.json")).unwrap();
    *package.lock() = release_package("v99.0.0", &binary, true);
    assert_eq!(upgrader.install(&update("v99.0.0"), &token).await.unwrap(), Upgraded::Done);
    assert_eq!(std::fs::read(service.root.join("cores/manifest.json")).unwrap(), manifest);
    let (mode, again) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    assert!(!alive(restored));

    manager.stop().await.unwrap();
    assert_eq!(manager.state().core, CoreState::Stopped);
    assert!(!alive(again));
    manager.restart().await.unwrap();
    let (mode, fifth) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    // 接管自己占用的服务与启动相同；已在运行时直接返回
    manager.take_over().await.unwrap();
    assert_eq!(running(&manager.state().core).1, fifth);
    manager.stop().await.unwrap();
    manager.take_over().await.unwrap();
    let (mode, sixth) = running(&manager.state().core);
    assert_eq!(mode, RunMode::Service);
    assert!(!alive(fifth));
    manager.shutdown().await;
    assert_eq!(manager.state().core, CoreState::Stopped);
    assert!(!alive(sixth));
    service.terminate().await;

    // 卸载删除服务的状态目录（可信内核、所有者目录）
    assert_eq!(admin.run(ServiceAction::Uninstall, ServiceFiles::default()).await.unwrap(), Ran::Finished);
    assert!(!service.root.join("state").exists());
}
