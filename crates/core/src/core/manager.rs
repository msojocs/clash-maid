//! CoreManager：独占内核状态的 actor（docs/02-core.md §3–6）。
//!
//! 所有操作经由命令队列串行执行。启动中的长操作（校验、就绪探测）可以被 Stop / Shutdown 取消。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use cm_config::settings::CoreChannel;
use cm_config::{AppPaths, AppSettings, ConfigStore, Profiles};
use cm_mihomo::{Endpoint, MihomoClient};
use cm_service_ipc::client::Watcher;
use cm_service_ipc::{Event as ServiceEvent, IpcError, RuntimeBundle};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_yaml_ng::Value;
use tokio::runtime::Handle;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::apply::{self, ApplyPlan};
use super::backoff::{CrashDecision, CrashTracker, ExpBackoff};
use super::bundle;
use super::locator::{CoreBinary, CoreLocator};
use super::output::CoreOutput;
use super::process::{ExitInfo, Sidecar, SidecarSpec};
use super::service::{self, ServiceClient, ServiceProbe};
use super::validator::Validator;
use crate::controller::Controller;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::{CoreEvent, Notice, NoticeLevel};
use crate::runtime::RuntimeConfig;
use crate::task::cancellable;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// 就绪探测的单次请求超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const SERVICE_CHECK: Duration = Duration::from_secs(30);
/// 服务维护守卫的上限，防止守卫泄漏后一直不报告崩溃
const MAINTENANCE_LIMIT: Duration = Duration::from_secs(3600);
/// 守卫释放后再等一会：服务停止后租约断开的通知可能晚到
const MAINTENANCE_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// 普通权限子进程，由本应用直接管理
    Sidecar,
    /// 由 clash-maid-service 代为启动
    Service,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceHealth {
    Unknown,
    NotInstalled,
    Ready,
    /// 服务在运行，但当前用户不在允许列表里
    Unauthorized,
    VersionMismatch {
        service: String,
        expected: String,
    },
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum CoreState {
    Stopped,
    Starting {
        mode: RunMode,
    },
    Running {
        mode: RunMode,
        pid: Option<u32>,
        version: String,
        since: SystemTime,
    },
    Reloading {
        mode: RunMode,
    },
    Stopping,
    /// 意外退出，等待自动重启
    Crashed {
        error: CoreError,
        retry_at: Instant,
        attempt: u32,
    },
    /// 启动失败或多次重启失败，等待用户处理
    Failed {
        error: CoreError,
        last_output: Vec<String>,
    },
}

impl CoreState {
    /// 控制器可以访问（重载期间也可以）
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. } | Self::Reloading { .. })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunState {
    pub core: CoreState,
    pub service: ServiceHealth,
    /// 服务报告的版本，连不上时为 None
    pub service_version: Option<String>,
    pub is_elevated: bool,
    /// `is_elevated || service == Ready`
    pub tun_capable: bool,
    pub controller: Endpoint,
    pub core_version: Option<String>,
    pub core_path: Option<PathBuf>,
    pub channel: CoreChannel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// 用户关闭内核
    User,
    AppExit,
    /// 重启、切换通道等短暂中断
    Restart,
    /// 放弃自动重启（内核已经不在运行）
    Failure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyStrategy {
    Noop,
    /// 内核没有运行，下次启动时生效
    Deferred,
    Patch,
    Reload,
    Restart,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ApplyReport {
    pub strategy: ApplyStrategy,
    pub warnings: Vec<String>,
    pub discarded_keys: Vec<String>,
}

/// 停止内核之前的处理。系统代理指向本应用时应在这里恢复，否则用户会断网。
pub trait StopHook: Send + Sync {
    /// 对 `User`、`AppExit` 在停止之前调用，对 `Failure` 在进入 Failed 之后调用
    fn before_stop(&self, reason: StopReason) -> BoxFuture<'_, ()>;
}

pub struct CoreManagerDeps {
    pub paths: AppPaths,
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub profiles: Arc<ConfigStore<Profiles>>,
    pub locator: Arc<CoreLocator>,
    pub validator: Arc<Validator>,
    pub controller: Controller,
    pub output: Arc<CoreOutput>,
    pub events: broadcast::Sender<CoreEvent>,
    pub is_elevated: bool,
    /// 特权服务；None 时只用 Sidecar 模式
    pub service: Option<ServiceClient>,
}

type Reply<T> = oneshot::Sender<Result<T>>;

enum Command {
    Start(Reply<()>),
    TakeOver(Reply<()>),
    Stop(StopReason, Reply<()>),
    Restart(Option<Arc<RuntimeConfig>>, Reply<ApplyStrategy>),
    Apply(Arc<RuntimeConfig>, Reply<ApplyReport>),
    ServiceProbe(ServiceProbe),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Default)]
struct Shared {
    /// 当前启动操作的取消令牌
    op: Mutex<CancellationToken>,
    hook: Mutex<Option<Arc<dyn StopHook>>>,
    /// 服务维护（安装、修复、卸载）在这个时刻之前进行
    maintenance: Mutex<Option<Instant>>,
}

/// 见 [`CoreManager::service_maintenance`]
pub struct ServiceMaintenance {
    shared: Arc<Shared>,
    grace: Duration,
}

impl ServiceMaintenance {
    /// 释放后维护期再持续这么久，例如等用户在终端里运行手动命令
    pub fn linger(mut self, grace: Duration) {
        self.grace = grace;
    }
}

impl Drop for ServiceMaintenance {
    fn drop(&mut self) {
        *self.shared.maintenance.lock() = Some(Instant::now() + self.grace);
    }
}

/// CoreManager 的句柄，可以随意克隆。所有句柄释放后 actor 停止内核并退出。
#[derive(Clone)]
pub struct CoreManager {
    tx: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<Arc<RunState>>,
    client: MihomoClient,
    shared: Arc<Shared>,
    service: Option<ServiceClient>,
}

impl CoreManager {
    pub fn spawn(rt: &Handle, deps: CoreManagerDeps) -> Result<Self> {
        crate::ensure_crypto_provider();
        let _guard = rt.enter();
        let endpoint = deps.controller.endpoint().clone();
        let client = MihomoClient::new(endpoint.clone())?;
        let probe = client.timed(PROBE_TIMEOUT);
        let tun_capable = deps.is_elevated;
        let initial = RunState {
            core: CoreState::Stopped,
            service: ServiceHealth::Unknown,
            service_version: None,
            is_elevated: deps.is_elevated,
            tun_capable,
            controller: endpoint,
            core_version: None,
            core_path: None,
            channel: deps.settings.get().core.channel,
        };
        let (state_tx, state_rx) = watch::channel(Arc::new(initial));
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::default());
        let service = deps.service.clone();
        if let Some(service) = service.clone() {
            rt.spawn(check_service_periodically(service, tx.downgrade()));
        }
        let actor = Actor {
            deps,
            shared: shared.clone(),
            rx,
            state: state_tx,
            client: client.clone(),
            probe,
            instance: None,
            binary: None,
            active: None,
            desired: None,
            crashes: CrashTracker::default(),
            retry_at: None,
            backlog: VecDeque::new(),
        };
        rt.spawn(actor.run());
        Ok(Self { tx, state: state_rx, client, shared, service })
    }

    pub fn state(&self) -> Arc<RunState> {
        self.state.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<RunState>> {
        self.state.clone()
    }

    /// 连接本地控制器的客户端。内核没有运行时请求会以连接错误失败。
    pub fn client(&self) -> &MihomoClient {
        &self.client
    }

    /// 配置了系统服务时返回服务客户端
    pub(crate) fn service(&self) -> Option<&ServiceClient> {
        self.service.as_ref()
    }

    pub fn set_stop_hook(&self, hook: Arc<dyn StopHook>) {
        *self.shared.hook.lock() = Some(hook);
    }

    /// 用当前的运行时配置（最近一次 [`apply`](Self::apply) 的配置）启动内核；已在运行时直接返回
    pub async fn start(&self) -> Result<()> {
        self.request(Command::Start).await
    }

    /// 另一个用户占用服务时，用户确认后接管：服务停止对方的内核，再启动这边的（docs/03-service.md §5）。
    /// 已在运行时直接返回
    pub async fn take_over(&self) -> Result<()> {
        self.request(Command::TakeOver).await
    }

    pub async fn stop(&self) -> Result<()> {
        self.cancel_current();
        self.request(|reply| Command::Stop(StopReason::User, reply)).await
    }

    pub async fn restart(&self) -> Result<()> {
        self.cancel_current();
        self.request(|reply| Command::Restart(None, reply)).await.map(drop)
    }

    /// 换用新配置重启（内核通道、控制器地址等只能通过重启生效的修改）。
    /// 用户停止了内核时只记录配置（[`ApplyStrategy::Deferred`]）；正在进行的启动会先完成。
    /// Failed 状态下的处理与 [`apply`](Self::apply) 相同。
    pub async fn restart_with(&self, config: Arc<RuntimeConfig>) -> Result<ApplyStrategy> {
        self.request(|reply| Command::Restart(Some(config), reply)).await
    }

    /// 下发新的运行时配置。内核没有运行时只记录下来（[`ApplyStrategy::Deferred`]）。
    /// 处于 Failed 状态时用新配置重新启动，再次失败时同样返回 Deferred，错误在状态里。
    /// 返回错误说明内核仍在用旧配置运行（或者回滚失败、重启也失败）。
    pub async fn apply(&self, config: Arc<RuntimeConfig>) -> Result<ApplyReport> {
        self.request(|reply| Command::Apply(config, reply)).await
    }

    /// 立即检查服务状态（安装、修复服务之后），不等下一次定时检查。服务刚变为可用、
    /// 按设置应该用服务模式时，正在运行的内核会切换过去。需要在 tokio 上调用
    pub async fn check_service(&self) -> ServiceHealth {
        let Some(service) = &self.service else { return ServiceHealth::Unknown };
        let probe = service.probe().await;
        let health = probe.health.clone();
        let _ = self.tx.send(Command::ServiceProbe(probe));
        health
    }

    /// 应用要安装、修复或卸载服务。守卫存在期间服务停止造成的租约断开不算崩溃：
    /// 不发出 CoreCrashed，立即重新启动内核（服务不可用时按设置改为 Sidecar）
    pub fn service_maintenance(&self) -> ServiceMaintenance {
        *self.shared.maintenance.lock() = Some(Instant::now() + MAINTENANCE_LIMIT);
        ServiceMaintenance { shared: self.shared.clone(), grace: MAINTENANCE_GRACE }
    }

    /// 应用退出：恢复系统代理、停止内核。之后的命令都会失败。
    pub async fn shutdown(&self) {
        self.cancel_current();
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Shutdown(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    fn cancel_current(&self) {
        self.shared.op.lock().cancel();
    }

    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<T> {
        let closed = || CoreError::new(ErrorKind::Cancelled, "the core manager has shut down");
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }
}

/// 运行中的内核
enum Instance {
    Sidecar(Sidecar),
    Service(Box<ServiceCore>),
}

/// 由服务代为运行的内核
struct ServiceCore {
    service: ServiceClient,
    pid: u32,
    /// 租约，同时接收内核退出、重启的事件
    watcher: Watcher,
    /// 把服务侧的内核输出转到本地
    _logs: AbortOnDropHandle<()>,
}

enum InstanceEvent {
    Exited(ExitInfo),
    Service(std::result::Result<ServiceEvent, IpcError>),
}

impl Instance {
    fn mode(&self) -> RunMode {
        match self {
            Self::Sidecar(_) => RunMode::Sidecar,
            Self::Service(_) => RunMode::Service,
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Sidecar(sidecar) => sidecar.pid(),
            Self::Service(core) => Some(core.pid),
        }
    }

    /// Sidecar 的输出中出现控制器监听的消息时触发；服务在控制器可用之后才回复
    fn ready(&self) -> Option<Arc<Notify>> {
        match self {
            Self::Sidecar(sidecar) => Some(sidecar.ready()),
            Self::Service(_) => None,
        }
    }

    async fn next_event(&mut self) -> InstanceEvent {
        match self {
            Self::Sidecar(sidecar) => InstanceEvent::Exited(sidecar.exited().await),
            Self::Service(core) => InstanceEvent::Service(core.watcher.next().await),
        }
    }

    async fn stop(self) {
        match self {
            Self::Sidecar(sidecar) => {
                sidecar.stop().await;
            }
            Self::Service(core) => stop_service_core(&core.service).await,
        }
    }
}

impl InstanceEvent {
    /// 等待就绪期间收到任何事件都说明内核没能起来
    fn into_start_error(self) -> CoreError {
        let description = match self {
            Self::Exited(info) => info.description,
            Self::Service(Ok(ServiceEvent::CoreExited { code, .. })) => exit_status(code),
            Self::Service(Ok(ServiceEvent::CoreRestarted { .. })) => "restarted by the system service".into(),
            Self::Service(Ok(ServiceEvent::TakenOver)) => return taken_over(),
            Self::Service(Err(e)) => return lost_service(e),
        };
        CoreError::new(ErrorKind::CoreStartFailed, format!("the core exited during startup ({description})"))
    }
}

struct Actor {
    deps: CoreManagerDeps,
    shared: Arc<Shared>,
    rx: mpsc::UnboundedReceiver<Command>,
    state: watch::Sender<Arc<RunState>>,
    client: MihomoClient,
    probe: MihomoClient,
    instance: Option<Instance>,
    /// Sidecar 模式使用的内核
    binary: Option<CoreBinary>,
    /// 内核当前加载的配置
    active: Option<Arc<RuntimeConfig>>,
    /// 最近一次下发的配置，启动时使用
    desired: Option<Arc<RuntimeConfig>>,
    crashes: CrashTracker,
    retry_at: Option<tokio::time::Instant>,
    /// 合并 Apply 时读出的其他命令
    backlog: VecDeque<Command>,
}

impl Actor {
    async fn run(mut self) {
        loop {
            let command = match self.backlog.pop_front() {
                Some(command) => command,
                None => tokio::select! {
                    command = self.rx.recv() => match command {
                        Some(command) => command,
                        None => {
                            self.stop(StopReason::AppExit).await;
                            return;
                        }
                    },
                    event = next_event(&mut self.instance) => {
                        self.on_instance_event(event).await;
                        continue;
                    }
                    () = sleep_until(self.retry_at) => {
                        self.retry_at = None;
                        self.recover().await;
                        continue;
                    }
                },
            };
            match command {
                Command::Start(reply) => {
                    let _ = reply.send(self.user_start(false).await);
                }
                Command::TakeOver(reply) => {
                    let _ = reply.send(self.user_start(true).await);
                }
                Command::Stop(reason, reply) => {
                    self.stop(reason).await;
                    let _ = reply.send(Ok(()));
                }
                Command::Restart(config, reply) => {
                    let _ = reply.send(self.restart(config).await);
                }
                Command::Apply(config, reply) => {
                    let (config, reply) = self.latest_apply(config, reply);
                    let _ = reply.send(self.apply(config).await);
                }
                Command::ServiceProbe(probe) => self.on_service_probe(probe).await,
                Command::Shutdown(reply) => {
                    self.stop(StopReason::AppExit).await;
                    let _ = reply.send(());
                    return;
                }
            }
        }
    }

    /// 队列中紧接着的多个 Apply 只执行最后一个
    fn latest_apply(
        &mut self,
        mut config: Arc<RuntimeConfig>,
        mut reply: Reply<ApplyReport>,
    ) -> (Arc<RuntimeConfig>, Reply<ApplyReport>) {
        while let Ok(command) = self.rx.try_recv() {
            match command {
                Command::Apply(next, next_reply) => {
                    let _ =
                        reply.send(Err(CoreError::new(ErrorKind::Cancelled, "superseded by a newer configuration")));
                    (config, reply) = (next, next_reply);
                }
                other => {
                    self.backlog.push_back(other);
                    break;
                }
            }
        }
        (config, reply)
    }

    fn set_core(&self, core: CoreState) {
        self.state.send_modify(|s| Arc::make_mut(s).core = core);
    }

    fn core(&self) -> CoreState {
        self.state.borrow().core.clone()
    }

    fn emit(&self, event: CoreEvent) {
        let _ = self.deps.events.send(event);
    }

    async fn run_hook(&self, reason: StopReason) {
        let hook = self.shared.hook.lock().clone();
        if let Some(hook) = hook {
            hook.before_stop(reason).await;
        }
    }

    /// 返回服务是否刚变为可用
    fn set_service(&self, probe: ServiceProbe) -> bool {
        let mut became_ready = false;
        self.state.send_if_modified(|s| {
            if s.service == probe.health && s.service_version == probe.version {
                return false;
            }
            let s = Arc::make_mut(s);
            if s.service != probe.health {
                tracing::info!(health = ?probe.health, "the system service status changed");
            }
            became_ready = probe.health == ServiceHealth::Ready && s.service != ServiceHealth::Ready;
            s.tun_capable = s.is_elevated || probe.health == ServiceHealth::Ready;
            s.service = probe.health;
            s.service_version = probe.version;
            true
        });
        became_ready
    }

    /// 服务刚变为可用（例如用户刚安装了服务）时，按设置把 Sidecar 内核切换到服务
    async fn on_service_probe(&mut self, probe: ServiceProbe) {
        if !self.set_service(probe) {
            return;
        }
        let Some(config) = self.active.clone() else { return };
        if matches!(self.core(), CoreState::Running { mode: RunMode::Sidecar, .. })
            && self.decide_mode(&config) == RunMode::Service
        {
            tracing::info!("the system service is available, moving the core to it");
            if let Err(e) = self.restart(None).await {
                tracing::warn!("cannot move the core to the system service: {e}");
            }
        }
    }

    /// 按服务状态和设置选择运行模式。TUN 取设置的值：没有权限时生成结果里关掉了，但用户想要
    fn decide_mode(&self, config: &RuntimeConfig) -> RunMode {
        let tun = config.tun_forced_off
            || config.config.get("tun").and_then(|tun| tun.get("enable")).and_then(Value::as_bool).unwrap_or(false);
        let prefer_service = self.deps.settings.get().core.prefer_service;
        service::decide_run_mode(&self.state.borrow().service, tun, prefer_service)
    }

    fn set_controller(&self, endpoint: Endpoint) -> Result<()> {
        // 所有 MihomoClient 克隆共享地址，探测用的客户端也随之改变
        self.client.retarget(endpoint.clone())?;
        self.state.send_if_modified(|s| {
            if s.controller == endpoint {
                return false;
            }
            Arc::make_mut(s).controller = endpoint;
            true
        });
        Ok(())
    }

    /// `force`：服务被另一个用户占用时接管
    async fn user_start(&mut self, force: bool) -> Result<()> {
        if self.instance.is_some() {
            return Ok(());
        }
        self.retry_at = None;
        self.crashes.reset();
        let result = self.start_with(force).await;
        if let Err(e) = &result {
            self.fail_or_stop(e.clone()).await;
        }
        result
    }

    async fn restart(&mut self, config: Option<Arc<RuntimeConfig>>) -> Result<ApplyStrategy> {
        if let Some(config) = config {
            self.desired = Some(config);
            match self.core() {
                CoreState::Stopped => return Ok(ApplyStrategy::Deferred),
                CoreState::Failed { .. } => return Ok(self.retry_failed().await),
                _ => {}
            }
        }
        self.stop(StopReason::Restart).await;
        self.user_start(false).await.map(|()| ApplyStrategy::Restart)
    }

    /// 配置变化后重试启动失败的内核。再次失败只体现在状态里：配置已经记下，修改本身是成功的，
    /// 否则内核坏掉时用户无法修改任何设置
    async fn retry_failed(&mut self) -> ApplyStrategy {
        match self.user_start(false).await {
            Ok(()) => ApplyStrategy::Restart,
            Err(_) => ApplyStrategy::Deferred,
        }
    }

    async fn fail_or_stop(&mut self, error: CoreError) {
        if error.is_cancelled() {
            self.set_core(CoreState::Stopped);
        } else {
            self.enter_failed(error, false).await;
        }
    }

    async fn enter_failed(&mut self, error: CoreError, notify: bool) {
        let last_output = self.deps.output.tail();
        self.enter_failed_with(error, last_output, notify).await;
    }

    async fn enter_failed_with(&mut self, error: CoreError, last_output: Vec<String>, notify: bool) {
        self.retry_at = None;
        self.set_core(CoreState::Failed { error: error.clone(), last_output: last_output.clone() });
        self.run_hook(StopReason::Failure).await;
        if notify {
            self.emit(CoreEvent::CoreFailed { error, last_output });
        }
    }

    async fn start(&mut self) -> Result<()> {
        self.start_with(false).await
    }

    async fn start_with(&mut self, force: bool) -> Result<()> {
        let token = CancellationToken::new();
        *self.shared.op.lock() = token.clone();
        let result = self.start_inner(&token, force).await;
        if let Err(e) = &result
            && !e.is_cancelled()
        {
            tracing::warn!("cannot start the core: {e}");
        }
        result
    }

    async fn start_inner(&mut self, token: &CancellationToken, force: bool) -> Result<()> {
        let config = self
            .desired
            .clone()
            .ok_or_else(|| CoreError::new(ErrorKind::CoreStartFailed, "no runtime configuration has been generated"))?;
        if let Some(service) = self.deps.service.clone() {
            let probe = cancellable(token, async { Ok(service.probe().await) }).await?;
            self.set_service(probe);
        }
        let mode = self.decide_mode(&config);
        self.set_core(CoreState::Starting { mode });
        let channel = self.deps.settings.get().core.channel;
        if mode == RunMode::Sidecar {
            return self.start_sidecar(token, config, channel).await;
        }
        match self.start_service(token, config.clone(), channel, force).await {
            // 只是偏好服务模式（没有开启 TUN）时，服务这边的问题不妨碍直接运行内核
            Err(e) if falls_back(&e) && !wants_tun(&config) => {
                tracing::warn!("cannot start the core through the system service, running it directly: {e}");
                self.set_core(CoreState::Starting { mode: RunMode::Sidecar });
                self.start_sidecar(token, config, channel).await
            }
            result => result,
        }
    }

    async fn start_sidecar(
        &mut self,
        token: &CancellationToken,
        config: Arc<RuntimeConfig>,
        channel: CoreChannel,
    ) -> Result<()> {
        let binary = cancellable(token, self.deps.locator.resolve(channel)).await?;
        cancellable(token, self.deps.validator.check(&binary, &config.yaml)).await?;
        self.write_config(&config.yaml).await?;
        let controller = self.deps.controller.clone();
        tokio::task::spawn_blocking(move || controller.prepare()).await??;
        self.set_controller(self.deps.controller.endpoint().clone())?;

        self.deps.output.begin(format!("starting {} {}", binary.path.display(), binary.version));
        let spec = SidecarSpec {
            binary: binary.path.clone(),
            home: self.deps.paths.mihomo_home(),
            config: self.deps.paths.runtime_config_file(),
            controller: &self.deps.controller,
        };
        let mut instance = Instance::Sidecar(Sidecar::spawn(spec, self.deps.output.clone()).await?);
        let version = match self.wait_ready(&mut instance, token).await {
            Ok(version) => version,
            Err(e) => {
                // 等进程完全退出：残留的进程退出时会删除新进程的 socket
                instance.stop().await;
                return Err(e);
            }
        };
        let path = binary.path.clone();
        self.binary = Some(binary);
        self.running(instance, config, version, Some(path), channel).await;
        Ok(())
    }

    /// 配置和它引用的文件一起交给服务，服务校验后启动受信任的内核，控制器可以连接时才回复
    async fn start_service(
        &mut self,
        token: &CancellationToken,
        config: Arc<RuntimeConfig>,
        channel: CoreChannel,
        force: bool,
    ) -> Result<()> {
        let service = self.deps.service.clone().ok_or_else(|| CoreError::internal("no system service client"))?;
        let bundle = self.bundle(&config).await?;
        // 先建立租约再启动，避免内核在宽限期里被停止
        let watcher = cancellable(token, service.watch()).await?;
        let since = cancellable(token, service.log_seq()).await?;
        self.deps.output.begin(format!("starting the {channel:?} core through the system service"));
        let logs = service.pump_logs(since, self.deps.output.clone());
        let started = match cancellable(token, service.start(channel, bundle, force)).await {
            Ok(started) => started,
            Err(e) => {
                if e.is_cancelled() {
                    // 服务会把启动做完，之后再停止
                    stop_service_core(&service).await;
                }
                return Err(e);
            }
        };
        let mut instance = Instance::Service(Box::new(ServiceCore { service, pid: started.pid, watcher, _logs: logs }));
        let ready = match self.set_controller(started.controller) {
            Ok(()) => self.wait_ready(&mut instance, token).await,
            Err(e) => Err(e),
        };
        let version = match ready {
            Ok(version) => version,
            Err(e) => {
                instance.stop().await;
                return Err(e);
            }
        };
        self.binary = None;
        self.running(instance, config, version, None, channel).await;
        Ok(())
    }

    /// 服务模式下的运行时配置，读文件在阻塞线程上进行
    async fn bundle(&self, config: &RuntimeConfig) -> Result<RuntimeBundle> {
        let mapping = config.config.clone();
        let home = self.deps.paths.mihomo_home();
        let bundle = tokio::task::spawn_blocking(move || bundle::build(&mapping, &home)).await??;
        for warning in &bundle.warnings {
            tracing::warn!("runtime config for the system service: {warning}");
        }
        Ok(bundle.bundle)
    }

    async fn running(
        &mut self,
        instance: Instance,
        config: Arc<RuntimeConfig>,
        version: String,
        core_path: Option<PathBuf>,
        channel: CoreChannel,
    ) {
        self.restore_selections(&config).await;
        let (mode, pid) = (instance.mode(), instance.pid());
        self.state.send_modify(|s| {
            let s = Arc::make_mut(s);
            s.core = CoreState::Running { mode, pid, version: version.clone(), since: SystemTime::now() };
            s.core_version = Some(version);
            s.core_path = core_path;
            s.channel = channel;
        });
        self.instance = Some(instance);
        self.active = Some(config);
    }

    /// 指数退避探测；日志中出现控制器监听的消息时立即重试
    async fn wait_ready(&self, instance: &mut Instance, token: &CancellationToken) -> Result<String> {
        let ready = instance.ready();
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        let mut backoff = ExpBackoff::readiness();
        loop {
            let last_error = match self.probe_ready().await {
                Ok(Some(version)) => return Ok(version),
                Ok(None) => "the configuration is still loading".to_owned(),
                Err(e) => e.to_string(),
            };
            let delay = backoff.next_delay();
            tokio::select! {
                biased;
                () = token.cancelled() => return Err(CoreError::cancelled()),
                event = instance.next_event() => return Err(event.into_start_error()),
                () = tokio::time::sleep_until(deadline) => {
                    return Err(CoreError::new(
                        ErrorKind::CoreStartFailed,
                        format!("the core did not become ready within {} seconds: {last_error}", READY_TIMEOUT.as_secs()),
                    ));
                }
                () = notified(ready.as_deref()) => backoff.reset(),
                () = tokio::time::sleep(delay) => {}
            }
        }
    }

    /// mihomo 先在后台启动控制器，再加载配置：`/version` 可用时配置可能还没生效，
    /// 这时发出的 PATCH 会被启动流程覆盖。GLOBAL 组出现说明代理和规则已经加载。
    async fn probe_ready(&self) -> Result<Option<String>> {
        let version = self.probe.version().await?;
        let proxies = self.client.proxies().await?;
        Ok(proxies.contains_key("GLOBAL").then_some(version.version))
    }

    /// 启动和重载会重建代理组，按订阅记录恢复 Selector 组的选择
    async fn restore_selections(&self, config: &RuntimeConfig) {
        let Some(uid) = &config.profile_uid else { return };
        let profiles = self.deps.profiles.get();
        let Some(item) = profiles.find(uid).filter(|item| !item.selected.is_empty()) else { return };
        let proxies = match self.client.proxies().await {
            Ok(proxies) => proxies,
            Err(e) => {
                tracing::warn!("cannot restore proxy selections: {e}");
                return;
            }
        };
        for (group, name) in apply::selections_to_restore(&proxies, &item.selected) {
            if let Err(e) = self.client.select(&group, &name).await {
                tracing::warn!(group, name, "cannot restore the selection: {e}");
            }
        }
    }

    async fn write_config(&self, yaml: &str) -> Result<()> {
        let path = self.deps.paths.runtime_config_file();
        let data = yaml.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || cm_config::fs::write_atomic(&path, &data, false)).await??;
        Ok(())
    }

    async fn stop(&mut self, reason: StopReason) {
        self.retry_at = None;
        if matches!(reason, StopReason::User | StopReason::AppExit) {
            self.run_hook(reason).await;
        }
        if let Some(instance) = self.instance.take() {
            self.set_core(CoreState::Stopping);
            instance.stop().await;
        }
        self.active = None;
        self.set_core(CoreState::Stopped);
    }

    async fn on_instance_event(&mut self, event: InstanceEvent) {
        match event {
            InstanceEvent::Exited(info) => self.on_unexpected_exit(info).await,
            InstanceEvent::Service(Ok(ServiceEvent::CoreExited { code, restarting: true, .. })) => {
                self.on_service_crash(code);
            }
            InstanceEvent::Service(Ok(ServiceEvent::CoreExited { code, last_lines, restarting: false })) => {
                self.instance = None;
                self.active = None;
                let error = CoreError::new(
                    ErrorKind::CoreCrashed,
                    format!(
                        "the core keeps exiting and the system service stopped restarting it ({})",
                        exit_status(code)
                    ),
                );
                tracing::warn!("{error}");
                let last_output = if last_lines.is_empty() { self.deps.output.tail() } else { last_lines };
                self.enter_failed_with(error, last_output, true).await;
            }
            InstanceEvent::Service(Ok(ServiceEvent::CoreRestarted { pid })) => self.on_service_restarted(pid).await,
            InstanceEvent::Service(Ok(ServiceEvent::TakenOver)) => {
                self.instance = None;
                let active = self.active.take();
                let error = taken_over();
                tracing::warn!("{error}");
                // 只是偏好服务模式时改为直接运行，不需要用户决定；开启了 TUN 时由用户决定是否接管回来
                if active.is_some_and(|config| !wants_tun(&config)) {
                    match self.start().await {
                        Ok(()) => {
                            let notice = Notice::new(NoticeLevel::Info, "notice.service_taken_over", "");
                            self.emit(CoreEvent::Notice(notice));
                        }
                        Err(e) if e.is_cancelled() => self.set_core(CoreState::Stopped),
                        Err(e) => self.enter_failed(e, true).await,
                    }
                    return;
                }
                self.enter_failed(error, true).await;
            }
            InstanceEvent::Service(Err(e)) => {
                self.instance = None;
                self.active = None;
                if self.in_maintenance() {
                    tracing::info!("the system service stopped for maintenance ({e}), starting the core again");
                    match self.start().await {
                        Ok(()) => {}
                        Err(e) if e.is_cancelled() => self.set_core(CoreState::Stopped),
                        Err(e) => self.record_crash(e).await,
                    }
                    return;
                }
                let error = lost_service(e);
                tracing::warn!("{error}");
                self.record_crash(error).await;
            }
        }
    }

    fn in_maintenance(&self) -> bool {
        self.shared.maintenance.lock().is_some_and(|until| Instant::now() < until)
    }

    async fn on_unexpected_exit(&mut self, info: ExitInfo) {
        self.instance = None;
        self.active = None;
        let error =
            CoreError::new(ErrorKind::CoreCrashed, format!("the core exited unexpectedly ({})", info.description));
        tracing::warn!("{error}");
        self.record_crash(error).await;
    }

    /// 服务按同样的退避自己重启内核，这里只更新状态，不安排重试
    fn on_service_crash(&mut self, code: Option<i32>) {
        let error =
            CoreError::new(ErrorKind::CoreCrashed, format!("the core exited unexpectedly ({})", exit_status(code)));
        tracing::warn!("{error}");
        let (delay, attempt) = match self.crashes.record(Instant::now()) {
            CrashDecision::Retry { delay, attempt } => (delay, attempt),
            // 计数与服务不同步时以服务为准，它还在重启
            CrashDecision::GiveUp => (Duration::ZERO, 0),
        };
        self.set_core(CoreState::Crashed { error: error.clone(), retry_at: Instant::now() + delay, attempt });
        self.emit(CoreEvent::CoreCrashed { error, attempt });
    }

    /// 服务重启的内核加载的是最近一次暂存的配置，即 `active`
    async fn on_service_restarted(&mut self, pid: u32) {
        let Some(mut instance) = self.instance.take() else { return };
        if let Instance::Service(core) = &mut instance {
            core.pid = pid;
        }
        let token = CancellationToken::new();
        *self.shared.op.lock() = token.clone();
        let version = match self.wait_ready(&mut instance, &token).await {
            Ok(version) => version,
            Err(e) => {
                instance.stop().await;
                self.active = None;
                if e.is_cancelled() {
                    self.set_core(CoreState::Stopped);
                } else {
                    tracing::warn!("the restarted core is not usable: {e}");
                    self.record_crash(e).await;
                }
                return;
            }
        };
        if let Some(active) = self.active.clone() {
            self.restore_selections(&active).await;
        }
        self.state.send_modify(|s| {
            let s = Arc::make_mut(s);
            s.core = CoreState::Running {
                mode: RunMode::Service,
                pid: Some(pid),
                version: version.clone(),
                since: SystemTime::now(),
            };
            s.core_version = Some(version);
        });
        self.instance = Some(instance);
        self.emit(CoreEvent::CoreRecovered);
        // 内核不在运行期间下发的配置
        if let (Some(active), Some(desired)) = (self.active.clone(), self.desired.clone())
            && active.fingerprint != desired.fingerprint
            && let Err(e) = self.apply_running(active, desired).await
        {
            tracing::warn!("cannot apply the configuration changed while the core was down: {e}");
        }
    }

    async fn record_crash(&mut self, error: CoreError) {
        // 配置无效或找不到内核时重试也没有用
        if matches!(error.kind, ErrorKind::ConfigInvalid | ErrorKind::CoreNotFound) {
            self.enter_failed(error, true).await;
            return;
        }
        match self.crashes.record(Instant::now()) {
            CrashDecision::Retry { delay, attempt } => {
                let retry_at = Instant::now() + delay;
                self.retry_at = Some(tokio::time::Instant::from_std(retry_at));
                self.set_core(CoreState::Crashed { error: error.clone(), retry_at, attempt });
                self.emit(CoreEvent::CoreCrashed { error, attempt });
            }
            CrashDecision::GiveUp => self.enter_failed(error, true).await,
        }
    }

    async fn recover(&mut self) {
        match self.start().await {
            Ok(()) => self.emit(CoreEvent::CoreRecovered),
            Err(e) if e.is_cancelled() => self.set_core(CoreState::Stopped),
            Err(e) => self.record_crash(e).await,
        }
    }

    /// 内核运行时，只有成功加载的配置才成为 `desired`：被拒绝的配置不能在崩溃恢复时使用
    async fn apply(&mut self, config: Arc<RuntimeConfig>) -> Result<ApplyReport> {
        let mode = self.instance.as_ref().map(Instance::mode);
        let strategy = match (self.core(), mode, self.active.clone()) {
            (CoreState::Failed { .. }, ..) => {
                self.desired = Some(config.clone());
                self.retry_failed().await
            }
            // 例如开启 TUN 而服务可用，或者关闭了服务偏好
            (core, Some(mode), Some(_)) if core.is_running() && mode != self.decide_mode(&config) => {
                tracing::info!(from = ?mode, "the run mode changes, restarting the core");
                self.desired = Some(config.clone());
                self.stop(StopReason::Restart).await;
                self.retry_failed().await
            }
            (core, Some(_), Some(active)) if core.is_running() => self.apply_running(active, config.clone()).await?,
            _ => {
                self.desired = Some(config.clone());
                ApplyStrategy::Deferred
            }
        };
        Ok(ApplyReport { strategy, warnings: config.warnings.clone(), discarded_keys: config.discarded_keys.clone() })
    }

    async fn apply_running(&mut self, active: Arc<RuntimeConfig>, config: Arc<RuntimeConfig>) -> Result<ApplyStrategy> {
        match apply::plan(&active.config, &config.config) {
            ApplyPlan::Noop => {
                self.loaded(config);
                Ok(ApplyStrategy::Noop)
            }
            ApplyPlan::Patch(body) => match self.client.patch_configs(&body).await {
                Ok(()) => {
                    // 下次启动（Service 模式下是服务自行重启）时也要用新的配置
                    if let Err(e) = self.prepare(&config).await {
                        tracing::warn!("cannot save the runtime config: {e}");
                    }
                    self.loaded(config);
                    Ok(ApplyStrategy::Patch)
                }
                Err(e) => {
                    tracing::warn!("PATCH /configs failed, reloading instead: {e}");
                    self.reload(active, config).await
                }
            },
            ApplyPlan::Reload => self.reload(active, config).await,
        }
    }

    /// 校验 → 写文件 → PUT /configs。失败时用上一份配置回滚，回滚也失败就重启。
    async fn reload(&mut self, old: Arc<RuntimeConfig>, new: Arc<RuntimeConfig>) -> Result<ApplyStrategy> {
        let running = self.core();
        let mode = self.instance.as_ref().map(Instance::mode).ok_or_else(|| CoreError::internal("no running core"))?;
        self.set_core(CoreState::Reloading { mode });
        let path = match self.prepare(&new).await {
            Ok(path) => path,
            Err(e) => {
                self.set_core(running);
                return Err(e);
            }
        };
        let error = match self.client.reload_configs(&path, true).await {
            Ok(()) => {
                self.restore_selections(&new).await;
                self.loaded(new);
                self.set_core(running);
                return Ok(ApplyStrategy::Reload);
            }
            Err(e) => CoreError::from(e),
        };
        tracing::warn!("reload failed, rolling back: {error}");
        match self.load(&old).await {
            Ok(()) => {
                self.restore_selections(&old).await;
                self.set_core(running);
                Err(error.context("cannot reload the configuration"))
            }
            Err(rollback) => {
                tracing::warn!("rollback failed, restarting the core: {rollback}");
                self.desired = Some(new);
                self.stop(StopReason::Restart).await;
                match self.start().await {
                    Ok(()) => Ok(ApplyStrategy::Restart),
                    Err(e) => {
                        self.fail_or_stop(e.clone()).await;
                        Err(e)
                    }
                }
            }
        }
    }

    fn loaded(&mut self, config: Arc<RuntimeConfig>) {
        self.desired = Some(config.clone());
        self.active = Some(config);
    }

    /// 校验并写入配置，返回内核读取的路径。Service 模式下由服务校验，写到服务的工作目录里
    async fn prepare(&self, config: &RuntimeConfig) -> Result<PathBuf> {
        match &self.instance {
            Some(Instance::Service(core)) => {
                let bundle = self.bundle(config).await?;
                Ok(PathBuf::from(core.service.stage(bundle).await?))
            }
            _ => {
                let binary =
                    self.binary.as_ref().ok_or_else(|| CoreError::internal("running core without a binary"))?;
                self.deps.validator.check(binary, &config.yaml).await?;
                self.write_config(&config.yaml).await?;
                Ok(self.deps.paths.runtime_config_file())
            }
        }
    }

    async fn load(&self, config: &RuntimeConfig) -> Result<()> {
        let path = self.prepare(config).await?;
        self.client.reload_configs(&path, true).await?;
        Ok(())
    }
}

/// 设置开启了 TUN。没有权限时生成结果里关掉了，但仍是用户的意图
pub(crate) fn wants_tun(config: &RuntimeConfig) -> bool {
    config.tun_forced_off
        || config.config.get("tun").and_then(|tun| tun.get("enable")).and_then(Value::as_bool).unwrap_or(false)
}

/// 服务模式启动失败时可以改为直接运行的错误。配置无效直接运行也一样。
/// 另一个用户占用服务时也直接运行，不打扰对方；开启了 TUN 时才由用户决定是否接管
fn falls_back(error: &CoreError) -> bool {
    matches!(
        error.kind,
        ErrorKind::Service
            | ErrorKind::ServiceBusy
            | ErrorKind::ServiceBundle
            | ErrorKind::CoreNotFound
            | ErrorKind::CoreStartFailed
    )
}

async fn stop_service_core(service: &ServiceClient) {
    if let Err(e) = service.stop().await {
        // 租约断开后服务也会在宽限期之后停止内核
        tracing::warn!("cannot stop the core in the system service: {e}");
    }
}

fn exit_status(code: Option<i32>) -> String {
    code.map_or_else(|| "terminated".to_owned(), |code| format!("exit code {code}"))
}

fn taken_over() -> CoreError {
    CoreError::new(ErrorKind::ServiceBusy, "another user took over the system service and stopped this core")
}

fn lost_service(e: IpcError) -> CoreError {
    CoreError::with_source(ErrorKind::Service, format!("lost the connection to the system service: {e}"), e)
}

/// 每 30 秒检查一次服务状态，第一次立即检查
async fn check_service_periodically(service: ServiceClient, tx: mpsc::WeakUnboundedSender<Command>) {
    let mut interval = tokio::time::interval(SERVICE_CHECK);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let probe = service.probe().await;
        let Some(tx) = tx.upgrade() else { return };
        if tx.send(Command::ServiceProbe(probe)).is_err() {
            return;
        }
    }
}

async fn next_event(instance: &mut Option<Instance>) -> InstanceEvent {
    match instance {
        Some(instance) => instance.next_event().await,
        None => std::future::pending().await,
    }
}

async fn notified(notify: Option<&Notify>) {
    match notify {
        Some(notify) => notify.notified().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
