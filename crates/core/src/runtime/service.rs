//! RuntimeService：生成运行时配置并交给 CoreManager（docs/04-config.md §6.5）。
//!
//! 生成、校验、下发、发布在一把锁里串行执行，发布的快照始终是内核正在用（或下次启动时用）的配置。

use std::collections::{BTreeSet, HashMap};
use std::fmt::Display;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use cg_config::enhance::{LocalController, ScriptTrial};
use cg_config::settings::{CoreChannel, parse_listen};
use cg_config::{AppSettings, ClashBase, ConfigStore, DnsConfig, Effects, Profiles, Uid, yaml};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use rand::Rng as _;
use serde_yaml_ng::{Mapping, Value};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};

use super::{GenerateInput, Generator, RuntimeConfig};
use crate::core::apply::PORT_KEYS;
use crate::core::bundle;
use crate::core::locator::CoreLocator;
use crate::core::manager::{ApplyReport, ApplyStrategy, CoreManager, CoreState, RunMode, RunState, wants_tun};
use crate::core::service::{ServiceClient, decide_run_mode};
use crate::core::validator::Validator;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::CoreEvent;
use crate::settings::EffectHandler;

pub struct RuntimeDeps {
    pub generator: Generator,
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub base: Arc<ConfigStore<ClashBase>>,
    pub dns: Arc<ConfigStore<DnsConfig>>,
    pub profiles: Arc<ConfigStore<Profiles>>,
    pub controller: LocalController,
    pub core: CoreManager,
    pub locator: Arc<CoreLocator>,
    pub validator: Arc<Validator>,
    pub events: broadcast::Sender<CoreEvent>,
}

/// 尚未保存的修改：切换订阅时的新订阅列表、编辑器里的文件内容
#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub profiles: Option<Arc<Profiles>>,
    pub texts: HashMap<Uid, String>,
}

#[derive(Clone)]
pub struct RuntimeService {
    inner: Arc<Inner>,
}

struct Inner {
    deps: RuntimeDeps,
    gate: tokio::sync::Mutex<()>,
    /// 已发出的刷新请求数
    requested: AtomicU64,
    /// 最近一次刷新开始时的请求数和结果
    last: Mutex<Option<(u64, Result<ApplyReport>)>>,
    current: watch::Sender<Option<Arc<RuntimeConfig>>>,
}

impl RuntimeService {
    pub fn spawn(rt: &Handle, deps: RuntimeDeps) -> Self {
        let state = deps.core.subscribe();
        let inner = Arc::new(Inner {
            deps,
            gate: tokio::sync::Mutex::new(()),
            requested: AtomicU64::new(0),
            last: Mutex::new(None),
            current: watch::Sender::new(None),
        });
        rt.spawn(follow_tun_capability(Arc::downgrade(&inner), state));
        Self { inner }
    }

    /// 最近一次下发的配置；还没有生成过时为 None
    pub fn current(&self) -> Option<Arc<RuntimeConfig>> {
        self.inner.current.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<RuntimeConfig>>> {
        self.inner.current.subscribe()
    }

    /// 按 store 中的内容重新生成并下发。并发的请求合并：排队期间已经有一次刷新开始，就直接用它的结果。
    pub async fn refresh(&self) -> Result<ApplyReport> {
        let inner = &self.inner;
        let ticket = inner.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let _gate = inner.gate.lock().await;
        if let Some((served, result)) = &*inner.last.lock()
            && *served >= ticket
        {
            return result.clone();
        }
        let served = inner.requested.load(Ordering::SeqCst);
        let result = inner.regenerate().await;
        *inner.last.lock() = Some((served, result.clone()));
        result
    }

    /// 用尚未保存的修改生成配置，校验并下发成功后调用 `commit` 保存。
    /// 生成、校验、下发失败时不保存，内核继续用原来的配置；保存失败时恢复原来的配置。
    pub async fn apply_candidate<T, F, Fut>(&self, candidate: Candidate, commit: F) -> Result<(T, ApplyReport)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let _gate = self.inner.gate.lock().await;
        self.inner.apply_candidate(candidate, commit).await
    }

    /// 保存一处可能影响运行时配置的修改（订阅、增强项文件）。在锁内用最新的订阅列表调用 `affects`：
    /// 不影响当前配置时直接 `commit`，否则与 [`apply_candidate`](Self::apply_candidate) 相同。
    /// 切换订阅也在这把锁里提交，所以判断结果不会过时。
    pub async fn save<T, F, Fut>(
        &self,
        candidate: Candidate,
        affects: impl FnOnce(&Profiles) -> bool,
        commit: F,
    ) -> Result<(T, Option<ApplyReport>)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let inner = &self.inner;
        let _gate = inner.gate.lock().await;
        let profiles = candidate.profiles.clone().unwrap_or_else(|| inner.deps.profiles.get());
        if !affects(&profiles) {
            return commit().await.map(|value| (value, None));
        }
        let (value, report) = inner.apply_candidate(candidate, commit).await?;
        Ok((value, Some(report)))
    }

    /// 只生成和校验，不下发：编辑器的“保存前校验”。找不到内核等无法校验的情况也算失败。
    pub async fn check(&self, candidate: Candidate) -> Result<RuntimeConfig> {
        let config = self.inner.generate(candidate).await?;
        self.inner.validate(&config, true).await?;
        Ok(config)
    }

    /// 只生成，不校验也不下发：可视化编辑器需要配置中的名字
    pub async fn preview(&self, candidate: Candidate) -> Result<RuntimeConfig> {
        self.inner.generate(candidate).await
    }

    /// 脚本试运行，不涉及内核，不用等锁
    pub async fn try_script(&self, candidate: Candidate, uid: Uid) -> Result<Option<ScriptTrial>> {
        self.inner.deps.generator.try_script(self.inner.input(candidate), uid).await
    }

    /// 重新生成配置并重启内核：内核通道、控制器地址等只能通过重启生效
    pub async fn restart_core(&self) -> Result<ApplyReport> {
        let inner = &self.inner;
        let _gate = inner.gate.lock().await;
        let config = Arc::new(inner.generate(Candidate::default()).await?);
        inner.check_listeners(&config.config)?;
        let strategy = inner.deps.core.restart_with(config.clone()).await?;
        let report = make_report(strategy, &config);
        inner.publish(config, &report);
        Ok(report)
    }
}

impl EffectHandler for RuntimeService {
    fn run(&self, effect: Effects) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let result = if effect == Effects::RESTART_CORE { self.restart_core().await } else { self.refresh().await };
            result.map(drop)
        })
    }
}

impl Inner {
    /// 持有锁时调用
    async fn apply_candidate<T, F, Fut>(&self, candidate: Candidate, commit: F) -> Result<(T, ApplyReport)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let config = Arc::new(self.generate(candidate).await?);
        if !self.service_will_validate(&config) {
            self.validate(&config, false).await?;
        }
        let report = match self.apply(config.clone()).await {
            Ok(report) => report,
            Err(e) => {
                // 通常内核已经回滚；回滚也失败时内核记下了这份配置，换回 store 中的
                self.restore().await;
                return Err(e);
            }
        };
        match commit().await {
            Ok(value) => {
                self.publish(config, &report);
                Ok((value, report))
            }
            Err(e) => {
                tracing::warn!("cannot save the change, restoring the previous configuration: {e}");
                self.restore().await;
                Err(e)
            }
        }
    }

    fn input(&self, candidate: Candidate) -> GenerateInput {
        let deps = &self.deps;
        GenerateInput {
            settings: deps.settings.get(),
            base: deps.base.get(),
            dns: deps.dns.get(),
            profiles: candidate.profiles.unwrap_or_else(|| deps.profiles.get()),
            controller: deps.controller.clone(),
            tun_capable: deps.core.state().tun_capable,
            texts: candidate.texts,
        }
    }

    async fn generate(&self, candidate: Candidate) -> Result<RuntimeConfig> {
        self.deps.generator.generate(self.input(candidate)).await
    }

    /// 内核正在服务模式下运行、且这份配置继续留在同通道的服务模式时，
    /// 紧接着的 `CoreManager::apply` 会经 `service.stage` 在服务侧完成校验，不需要重复本地预校验
    fn service_will_validate(&self, config: &RuntimeConfig) -> bool {
        let state = self.deps.core.state();
        let settings = self.deps.settings.get();
        matches!(
            state.core,
            CoreState::Running { mode: RunMode::Service, .. } | CoreState::Reloading { mode: RunMode::Service }
        ) && state.channel == settings.core.channel
            && decide_run_mode(&state.service, wants_tun(config), settings.core.prefer_service) == RunMode::Service
    }

    /// `strict` 为 false 时只有配置确实无效才算失败，找不到内核等情况跳过校验（启动内核时还会再校验）。
    /// 服务就绪且按设置应走服务模式时，优先经服务校验；服务不可用或旧版服务不支持时回退到本地内核。
    async fn validate(&self, config: &RuntimeConfig, strict: bool) -> Result<()> {
        let settings = self.deps.settings.get();
        let channel = settings.core.channel;
        let state = self.deps.core.state();
        let use_service =
            decide_run_mode(&state.service, wants_tun(config), settings.core.prefer_service) == RunMode::Service;

        let service_err = if use_service && let Some(service) = self.deps.core.service() {
            match self.validate_via_service(service, channel, config).await {
                Ok(()) => return Ok(()),
                Err(e) if matches!(e.kind, ErrorKind::ConfigInvalid | ErrorKind::ServiceBundle) => return Err(e),
                Err(e) => {
                    tracing::debug!("service config validation unavailable, falling back to local core: {e}");
                    Some(e)
                }
            }
        } else {
            None
        };

        let result = match self.deps.locator.resolve(channel).await {
            Ok(binary) => self.deps.validator.check(&binary, &config.yaml).await,
            Err(e) => Err(e),
        };
        match result {
            Err(e) if !strict && e.kind != ErrorKind::ConfigInvalid => {
                if let Some(svc_err) = service_err {
                    tracing::warn!("cannot validate the runtime config, skipped (service: {svc_err}; local: {e})");
                } else {
                    tracing::warn!("cannot validate the runtime config, skipped: {e}");
                }
                Ok(())
            }
            result => result,
        }
    }

    async fn validate_via_service(
        &self,
        service: &ServiceClient,
        channel: CoreChannel,
        config: &RuntimeConfig,
    ) -> Result<()> {
        let mapping = config.config.clone();
        let home = self.deps.generator.mihomo_home();
        let bundle = tokio::task::spawn_blocking(move || bundle::build(&mapping, &home)).await??;
        for warning in &bundle.warnings {
            tracing::warn!("runtime config for the system service: {warning}");
        }
        service.check_config(channel, bundle.bundle).await
    }

    async fn apply(&self, config: Arc<RuntimeConfig>) -> Result<ApplyReport> {
        self.check_listeners(&config.config)?;
        self.deps.core.apply(config).await
    }

    /// mihomo 监听失败时只记一条日志，所以下发之前先检查端口
    fn check_listeners(&self, config: &Mapping) -> Result<()> {
        check_duplicate_ports(config)?;
        if self.deps.core.state().core.is_running() {
            let current = self.current.borrow().clone();
            if let Some(current) = current {
                check_ports(&current.config, config)?;
            }
        }
        Ok(())
    }

    async fn regenerate(&self) -> Result<ApplyReport> {
        let config = Arc::new(self.generate(Candidate::default()).await?);
        let report = self.apply(config.clone()).await?;
        self.publish(config, &report);
        Ok(report)
    }

    /// 持有锁时调用：让内核回到 store 中的配置
    async fn restore(&self) {
        if let Err(e) = self.regenerate().await {
            tracing::warn!("cannot restore the runtime config: {e}");
        }
    }

    fn publish(&self, config: Arc<RuntimeConfig>, report: &ApplyReport) {
        let previous = self.current.send_replace(Some(config.clone()));
        let emit = |event| {
            let _ = self.deps.events.send(event);
        };
        if config.tun_forced_off && !previous.is_some_and(|p| p.tun_forced_off) {
            emit(CoreEvent::TunUnavailable);
        }
        if report.strategy != ApplyStrategy::Noop {
            emit(CoreEvent::ConfigApplied(report.clone()));
        }
    }
}

fn make_report(strategy: ApplyStrategy, config: &RuntimeConfig) -> ApplyReport {
    ApplyReport { strategy, warnings: config.warnings.clone(), discarded_keys: config.discarded_keys.clone() }
}

/// 服务就绪、提权状态变化后，TUN 能否开启也跟着变；设置开启了 TUN 时重新生成
async fn follow_tun_capability(inner: Weak<Inner>, mut state: watch::Receiver<Arc<RunState>>) {
    let mut capable = state.borrow_and_update().tun_capable;
    while state.changed().await.is_ok() {
        let now = state.borrow_and_update().tun_capable;
        if now == capable {
            continue;
        }
        capable = now;
        let Some(inner) = inner.upgrade() else { return };
        if !inner.deps.settings.get().tun.enable {
            continue;
        }
        tracing::info!(capable, "TUN capability changed, regenerating the runtime config");
        if let Err(e) = (RuntimeService { inner }).refresh().await {
            tracing::warn!("cannot apply the TUN change: {e}");
        }
    }
}

/// 内核监听的地址：不允许局域网连接时只监听回环地址
pub(crate) fn listen_host(config: &Mapping) -> IpAddr {
    if !config.get("allow-lan").and_then(Value::as_bool).unwrap_or(false) {
        return Ipv4Addr::LOCALHOST.into();
    }
    // `*` 和空值都表示所有地址
    yaml::str_of(config, "bind-address").and_then(|s| s.parse().ok()).unwrap_or(Ipv4Addr::UNSPECIFIED.into())
}

fn port_of(config: &Mapping, key: &str) -> Option<u16> {
    config.get(key).and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0)
}

fn ports(config: &Mapping) -> BTreeSet<u16> {
    PORT_KEYS.iter().filter_map(|key| port_of(config, key)).collect()
}

/// 外部控制器的地址；没有开启时为空串
fn controller_listen(config: &Mapping) -> Option<(&str, u16)> {
    yaml::str_of(config, "external-controller").and_then(|listen| parse_listen(listen).ok())
}

/// 两个入站（或入站和外部控制器）用同一个端口时，内核只能监听上其中一个，而且只记一条日志
fn check_duplicate_ports(config: &Mapping) -> Result<()> {
    let controller = controller_listen(config).map(|(_, port)| ("external-controller", port));
    let listeners = PORT_KEYS.iter().filter_map(|key| Some((*key, port_of(config, key)?))).chain(controller);
    let mut seen: Vec<(&str, u16)> = Vec::new();
    for (key, port) in listeners {
        if let Some((other, _)) = seen.iter().find(|(_, p)| *p == port) {
            return Err(CoreError::new(ErrorKind::PortInUse, format!("port {port} is set for both {other} and {key}")));
        }
        seen.push((key, port));
    }
    Ok(())
}

/// 随机挑一个现在能监听的端口，避开 `taken`。`base` 决定监听地址。
/// 取值低于 Linux（32768 起）和 Windows（49152 起）的临时端口范围，免得以后被出站连接占用。
pub fn random_port(base: &Mapping, taken: &[u16]) -> Option<u16> {
    let host = listen_host(base);
    let mut rng = rand::rng();
    (0..100)
        .map(|_| rng.random_range(10_000..=32_767))
        .find(|port| !taken.contains(port) && TcpListener::bind((host, *port)).is_ok())
}

/// 配置中由内核监听的端口：入站和外部控制器
pub(crate) fn held_ports(config: &Mapping) -> BTreeSet<u16> {
    let mut held = ports(config);
    held.extend(controller_listen(config).map(|(_, port)| port));
    held
}

/// 先试着绑定新增的端口，旧配置的端口由内核占着，不检查。
/// 外部控制器的监听地址写在它自己的设置里，与入站分开检查。
fn check_ports(active: &Mapping, new: &Mapping) -> Result<()> {
    let held = held_ports(active);
    let host = listen_host(new);
    for port in ports(new).difference(&held) {
        try_bind(host, *port)?;
    }
    if let Some((host, port)) = controller_listen(new)
        && !held.contains(&port)
    {
        // `:port` 监听所有地址
        try_bind(if host.is_empty() { "0.0.0.0" } else { host }, port)?;
    }
    Ok(())
}

fn try_bind<H: Display + Copy>(host: H, port: u16) -> Result<()>
where
    (H, u16): ToSocketAddrs,
{
    match TcpListener::bind((host, port)) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            Err(CoreError::new(ErrorKind::PortInUse, format!("port {port} is already in use")))
        }
        // Windows 上保留给 Hyper-V 等的端口范围
        Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied => {
            Err(CoreError::new(ErrorKind::PortInUse, format!("port {port} is reserved by the system")))
        }
        // 其他情况（例如地址不是本机的）交给内核处理
        Err(e) => {
            tracing::debug!(%host, port, "port check skipped: {e}");
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use cg_config::{AppPaths, ProfileItem, ProfileKind};

    use super::*;
    use crate::controller::Controller;
    use crate::core::manager::CoreManagerDeps;
    use crate::core::output::CoreOutput;

    #[test]
    fn port_checks() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let config = |text: String| yaml::parse_mapping(&text).unwrap();

        let old = config("mixed-port: 0\n".into());
        let new = config(format!("mixed-port: {port}\n"));
        let e = check_ports(&old, &new).unwrap_err();
        assert_eq!(e.kind, ErrorKind::PortInUse);
        assert!(e.detail.contains(&port.to_string()), "{e}");

        // 内核自己占着的端口，换成别的入站类型也不检查
        assert!(check_ports(&config(format!("socks-port: {port}\n")), &new).is_ok());

        assert_eq!(listen_host(&new), IpAddr::from(Ipv4Addr::LOCALHOST));
        assert_eq!(
            listen_host(&config("allow-lan: true\nbind-address: '*'\n".into())),
            IpAddr::from(Ipv4Addr::UNSPECIFIED)
        );
        assert_eq!(listen_host(&config("allow-lan: true\nbind-address: '::1'\n".into())).to_string(), "::1");
        assert_eq!(ports(&config("port: 1\nsocks-port: 2\nmixed-port: 70000\nredir-port: 1\n".into())), [1, 2].into());

        let e = check_duplicate_ports(&config("mixed-port: 7897\nport: 0\nsocks-port: 7897\n".into())).unwrap_err();
        assert_eq!(e.kind, ErrorKind::PortInUse);
        assert!(e.detail.contains("socks-port") && e.detail.contains("mixed-port"), "{e}");
        assert!(check_duplicate_ports(&config("mixed-port: 7897\nport: 0\nsocks-port: 0\n".into())).is_ok());

        // 外部控制器
        let e = check_duplicate_ports(&config("mixed-port: 9097\nexternal-controller: 127.0.0.1:9097\n".into()));
        assert!(e.unwrap_err().detail.contains("external-controller"));
        assert!(check_duplicate_ports(&config("mixed-port: 9097\nexternal-controller: ''\n".into())).is_ok());
        let controller = config(format!("external-controller: 127.0.0.1:{port}\n"));
        assert_eq!(check_ports(&old, &controller).unwrap_err().kind, ErrorKind::PortInUse);
        let all = config(format!("external-controller: ':{port}'\n"));
        assert!(check_ports(&controller, &all).is_ok());

        let random = random_port(&config("allow-lan: false\n".into()), &[port]).unwrap();
        assert!((10_000..32_768).contains(&random) && random != port);
        TcpListener::bind((Ipv4Addr::LOCALHOST, random)).unwrap();
    }

    pub(crate) struct Fixture {
        pub(crate) _tmp: tempfile::TempDir,
        pub(crate) paths: AppPaths,
        pub(crate) settings: Arc<ConfigStore<AppSettings>>,
        pub(crate) profiles: Arc<ConfigStore<Profiles>>,
        pub(crate) core: CoreManager,
        pub(crate) service: RuntimeService,
        pub(crate) events_tx: broadcast::Sender<CoreEvent>,
        pub(crate) events: broadcast::Receiver<CoreEvent>,
    }

    /// 没有可用的内核：内核一直处于停止状态，配置只记录下来
    pub(crate) fn setup() -> Fixture {
        setup_with_service(None)
    }

    fn setup_with_service(svc: Option<ServiceClient>) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::at(tmp.path().join("data"));
        paths.ensure().unwrap();
        let settings = Arc::new(ConfigStore::load(paths.settings_file()).0);
        let profiles = Arc::new(ConfigStore::load(paths.profiles_file()).0);
        let (events, rx) = broadcast::channel(16);
        let locator = Arc::new(CoreLocator::new(paths.cores_dir(), Vec::new()));
        let validator = Arc::new(Validator::new(paths.mihomo_home(), paths.check_config_file()));
        let controller = Controller::for_paths(&paths).unwrap();
        let rt = Handle::current();
        let core = CoreManager::spawn(
            &rt,
            CoreManagerDeps {
                paths: paths.clone(),
                settings: settings.clone(),
                profiles: profiles.clone(),
                locator: locator.clone(),
                validator: validator.clone(),
                controller: controller.clone(),
                output: CoreOutput::new(None),
                events: events.clone(),
                is_elevated: false,
                service: svc,
            },
        )
        .unwrap();
        let service = RuntimeService::spawn(
            &rt,
            RuntimeDeps {
                generator: Generator::new(paths.clone()),
                settings: settings.clone(),
                base: Arc::new(ConfigStore::load(paths.clash_base_file()).0),
                dns: Arc::new(ConfigStore::load(paths.dns_file()).0),
                profiles: profiles.clone(),
                controller: controller.local().clone(),
                core: core.clone(),
                locator,
                validator,
                events: events.clone(),
            },
        );
        Fixture { _tmp: tmp, paths, settings, profiles, core, service, events_tx: events, events: rx }
    }

    pub(crate) fn drain(rx: &mut broadcast::Receiver<CoreEvent>) -> Vec<CoreEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// 新建一个本地订阅（含增强项）并写入内容，返回订阅列表的候选值和订阅的 uid
    fn local_profile(f: &Fixture, text: &str) -> (Profiles, Uid) {
        let mut profiles = Profiles::clone(&f.profiles.get());
        let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "Demo"));
        for item in &added {
            std::fs::write(f.paths.profile_file(&item.file), item.kind.template()).unwrap();
        }
        std::fs::write(f.paths.profile_file(&added[0].file), text).unwrap();
        let uid = added[0].uid.clone();
        profiles.current = Some(uid.clone());
        (profiles, uid)
    }

    #[tokio::test]
    async fn refresh_publishes_and_notifies_once() {
        let mut f = setup();
        f.settings.update(|s| s.tun.enable = true).await.unwrap();
        let report = f.service.refresh().await.unwrap();
        assert_eq!(report.strategy, ApplyStrategy::Deferred);
        let current = f.service.current().unwrap();
        assert!(current.tun_forced_off);
        assert!(matches!(drain(&mut f.events).as_slice(), [CoreEvent::TunUnavailable, CoreEvent::ConfigApplied(_)]));

        // 并发的刷新合并成一到两次，TUN 不可用只提示一次
        let (a, b, c) = tokio::join!(f.service.refresh(), f.service.refresh(), f.service.refresh());
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        let events = drain(&mut f.events);
        assert!(!events.is_empty() && events.len() <= 2, "{events:?}");
        assert!(events.iter().all(|e| matches!(e, CoreEvent::ConfigApplied(_))), "{events:?}");
    }

    #[tokio::test]
    async fn candidates_commit_only_on_success() {
        let mut f = setup();
        f.settings.update(|s| s.dns.enable_override = true).await.unwrap();

        // 无法解析的订阅：不保存
        let (broken, _) = local_profile(&f, "proxies: [");
        let candidate = Candidate { profiles: Some(Arc::new(broken)), ..Default::default() };
        let e = f.service.apply_candidate(candidate, || async { Ok(()) }).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ProfileInvalid);
        assert!(f.service.current().is_none());

        // 找不到内核时跳过校验；开启 DNS 覆写后直接生效，不发确认事件
        let (profiles, uid) = local_profile(&f, "dns: { nameserver-policy: { 'geosite:cn': 223.5.5.5 } }\n");
        let candidate = Candidate { profiles: Some(Arc::new(profiles.clone())), ..Default::default() };
        let store = f.profiles.clone();
        let (changed, report) = f
            .service
            .apply_candidate(candidate.clone(), || async move { Ok(store.update(|p| *p = profiles).await?) })
            .await
            .unwrap();
        assert!(!changed.is_noop());
        assert_eq!(report.strategy, ApplyStrategy::Deferred);
        assert_eq!(f.service.current().unwrap().profile_uid.as_ref(), Some(&uid));
        assert_eq!(f.service.current().unwrap().dns_override, cg_config::enhance::DnsOverrideState::Applied);
        let events = drain(&mut f.events);
        assert!(matches!(events.as_slice(), [CoreEvent::ConfigApplied(_)]), "{events:?}");
        f.service.refresh().await.unwrap();
        assert!(matches!(drain(&mut f.events).as_slice(), [CoreEvent::ConfigApplied(_)]));
        let before = f.service.current().unwrap().fingerprint.clone();

        // 保存失败：恢复 store 中的配置
        let texts = HashMap::from([(uid.clone(), "mode: global\n".to_owned())]);
        let e = f
            .service
            .apply_candidate(Candidate { texts: texts.clone(), ..Default::default() }, || async {
                Err::<(), _>(CoreError::internal("disk full"))
            })
            .await
            .unwrap_err();
        assert_eq!(e.detail, "disk full");
        assert_eq!(f.service.current().unwrap().fingerprint, before);

        // 严格校验：找不到内核也算失败
        let e = f.service.check(Candidate { texts, ..Default::default() }).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::CoreNotFound);
    }

    async fn spawn_mock_service(dir: &std::path::Path, support_check: bool) -> (String, tokio::task::JoinHandle<()>) {
        use cg_service_ipc::{
            Connection, CoreInfo, ErrorCode, Owner, PROTOCOL_VERSION, Request, Response, ServiceStatus,
        };

        async fn serve_conn<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(stream: S, support_check: bool) {
            let mut conn = Connection::new(stream);
            let Ok(Request::Hello { .. }) = conn.recv().await else { return };
            let ack = Response::HelloAck { protocol: PROTOCOL_VERSION, service_version: "test".into() };
            if conn.send(&ack).await.is_err() {
                return;
            }
            while let Ok(req) = conn.recv::<Request>().await {
                let resp = match req {
                    Request::GetStatus => Response::Status(ServiceStatus {
                        service_version: "test".into(),
                        protocol: PROTOCOL_VERSION,
                        authorized: true,
                        owner: Owner::None,
                        core: None,
                    }),
                    Request::ListCores => Response::Cores(vec![CoreInfo {
                        channel: cg_service_ipc::CoreChannel::Stable,
                        version: "v1.19.13".into(),
                        sha256: "0".repeat(64),
                    }]),
                    Request::CheckConfig { bundle, .. } if support_check => {
                        let text = String::from_utf8_lossy(&bundle.config_yaml);
                        if text.contains("bad-marker") {
                            Response::error(ErrorCode::ConfigInvalid, "bad config")
                        } else {
                            Response::Ok
                        }
                    }
                    // 模拟旧版服务不认识 CheckConfig 而断开连接
                    Request::CheckConfig { .. } => return,
                    _ => Response::Ok,
                };
                if conn.send(&resp).await.is_err() {
                    return;
                }
            }
        }

        #[cfg(unix)]
        {
            let path = dir.join("mock-service.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve_conn(stream, support_check));
                }
            });
            (path.to_string_lossy().into_owned(), handle)
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            static PIPE_ID: AtomicU64 = AtomicU64::new(1);
            let _ = dir;
            let name = format!(
                r"\\.\pipe\clash-maid-rt-test-{}-{}",
                std::process::id(),
                PIPE_ID.fetch_add(1, Ordering::Relaxed)
            );
            let first = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
            let pipe_name = name.clone();
            let handle = tokio::spawn(async move {
                let mut server = first;
                loop {
                    if server.connect().await.is_err() {
                        break;
                    }
                    let connected = server;
                    server = match ServerOptions::new().create(&pipe_name) {
                        Ok(next) => next,
                        Err(_) => break,
                    };
                    tokio::spawn(serve_conn(connected, support_check));
                }
            });
            (name, handle)
        }
    }

    #[tokio::test]
    async fn validates_through_service_without_local_core() {
        use crate::core::manager::ServiceHealth;
        use crate::core::upgrade::{CoreUpgrader, UpgraderDeps};

        let mock_dir = tempfile::tempdir().unwrap();
        let (endpoint, server) = spawn_mock_service(mock_dir.path(), true).await;
        let client = ServiceClient::new(endpoint);
        let f = setup_with_service(Some(client.clone()));
        assert_eq!(f.core.check_service().await, ServiceHealth::Ready);
        let mut state = f.core.subscribe();
        state.wait_for(|s| s.service == ServiceHealth::Ready).await.unwrap();

        // 本地没有 mihomo 二进制，严格校验（编辑器保存前校验）仍能经服务完成
        let (profiles, uid) = local_profile(&f, "mode: rule\n");
        let candidate = Candidate { profiles: Some(Arc::new(profiles.clone())), ..Default::default() };
        f.service.check(candidate.clone()).await.unwrap();

        // 服务报告配置无效时直接拒绝，不提交
        let bad_texts = HashMap::from([(uid.clone(), "bad-marker: true\n".to_owned())]);
        let bad = Candidate { profiles: Some(Arc::new(profiles.clone())), texts: bad_texts };
        let e = f.service.check(bad.clone()).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ConfigInvalid);
        let e = f.service.apply_candidate(bad, || async { Ok(()) }).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ConfigInvalid);

        // CoreUpgrader 也能在缺少本地内核时从服务读到当前版本
        let upgrader = CoreUpgrader::new(UpgraderDeps {
            cores_dir: f.paths.cores_dir(),
            locator: Arc::new(CoreLocator::new(f.paths.cores_dir(), Vec::new())),
            settings: f.settings.clone(),
            core: f.core.clone(),
            config: f.service.subscribe(),
            service: Some(client),
            service_admin: None,
        });
        assert_eq!(upgrader.current_version(CoreChannel::Stable).await.as_deref(), Some("v1.19.13"));

        server.abort();
    }

    #[tokio::test]
    async fn falls_back_gracefully_for_legacy_service_without_check_rpc() {
        use crate::core::manager::ServiceHealth;

        let mock_dir = tempfile::tempdir().unwrap();
        let (endpoint, server) = spawn_mock_service(mock_dir.path(), false).await;
        let f = setup_with_service(Some(ServiceClient::new(endpoint)));
        assert_eq!(f.core.check_service().await, ServiceHealth::Ready);
        let mut state = f.core.subscribe();
        state.wait_for(|s| s.service == ServiceHealth::Ready).await.unwrap();

        let (profiles, _) = local_profile(&f, "mode: rule\n");
        let candidate = Candidate { profiles: Some(Arc::new(profiles)), ..Default::default() };
        // 非严格模式（apply_candidate）：旧版服务不支持 CheckConfig 且无本地内核时平滑跳过
        f.service.apply_candidate(candidate.clone(), || async { Ok(()) }).await.unwrap();
        // 严格模式（check）：服务和本地都无法校验时返回错误
        let e = f.service.check(candidate).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::CoreNotFound);

        server.abort();
    }
}
