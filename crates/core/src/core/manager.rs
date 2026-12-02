//! CoreManager：独占内核状态的 actor（docs/02-core.md §3–6）。
//!
//! 所有操作经由命令队列串行执行。启动中的长操作（校验、就绪探测）可以被 Stop / Shutdown 取消。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use cg_config::settings::CoreChannel;
use cg_config::{AppPaths, AppSettings, ConfigStore, Profiles};
use cg_mihomo::{Endpoint, MihomoClient};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::apply::{self, ApplyPlan};
use super::backoff::{CrashDecision, CrashTracker, ExpBackoff};
use super::locator::{CoreBinary, CoreLocator};
use super::output::CoreOutput;
use super::process::{ExitInfo, Sidecar, SidecarSpec};
use super::validator::Validator;
use crate::controller::Controller;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::CoreEvent;
use crate::runtime::RuntimeConfig;
use crate::task::cancellable;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// 就绪探测的单次请求超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// 普通权限子进程，由本应用直接管理
    Sidecar,
    /// 由 clash-gpui-service 代为启动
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
}

type Reply<T> = oneshot::Sender<Result<T>>;

enum Command {
    Start(Reply<()>),
    Stop(StopReason, Reply<()>),
    Restart(Option<Arc<RuntimeConfig>>, Reply<ApplyStrategy>),
    Apply(Arc<RuntimeConfig>, Reply<ApplyReport>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Default)]
struct Shared {
    /// 当前启动操作的取消令牌
    op: Mutex<CancellationToken>,
    hook: Mutex<Option<Arc<dyn StopHook>>>,
}

/// CoreManager 的句柄，可以随意克隆。所有句柄释放后 actor 停止内核并退出。
#[derive(Clone)]
pub struct CoreManager {
    tx: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<Arc<RunState>>,
    client: MihomoClient,
    shared: Arc<Shared>,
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
        let actor = Actor {
            deps,
            shared: shared.clone(),
            rx,
            state: state_tx,
            client: client.clone(),
            probe,
            sidecar: None,
            binary: None,
            active: None,
            desired: None,
            crashes: CrashTracker::default(),
            retry_at: None,
            backlog: VecDeque::new(),
        };
        rt.spawn(actor.run());
        Ok(Self { tx, state: state_rx, client, shared })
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

    pub fn set_stop_hook(&self, hook: Arc<dyn StopHook>) {
        *self.shared.hook.lock() = Some(hook);
    }

    /// 用当前的运行时配置（最近一次 [`apply`](Self::apply) 的配置）启动内核；已在运行时直接返回
    pub async fn start(&self) -> Result<()> {
        self.request(Command::Start).await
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

struct Actor {
    deps: CoreManagerDeps,
    shared: Arc<Shared>,
    rx: mpsc::UnboundedReceiver<Command>,
    state: watch::Sender<Arc<RunState>>,
    client: MihomoClient,
    probe: MihomoClient,
    sidecar: Option<Sidecar>,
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
                    info = exited(&mut self.sidecar) => {
                        self.on_unexpected_exit(info).await;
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
                    let _ = reply.send(self.user_start().await);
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

    async fn user_start(&mut self) -> Result<()> {
        if self.sidecar.is_some() {
            return Ok(());
        }
        self.retry_at = None;
        self.crashes.reset();
        let result = self.start().await;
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
        self.user_start().await.map(|()| ApplyStrategy::Restart)
    }

    /// 配置变化后重试启动失败的内核。再次失败只体现在状态里：配置已经记下，修改本身是成功的，
    /// 否则内核坏掉时用户无法修改任何设置
    async fn retry_failed(&mut self) -> ApplyStrategy {
        match self.user_start().await {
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
        self.retry_at = None;
        let last_output = self.deps.output.tail();
        self.set_core(CoreState::Failed { error: error.clone(), last_output: last_output.clone() });
        self.run_hook(StopReason::Failure).await;
        if notify {
            self.emit(CoreEvent::CoreFailed { error, last_output });
        }
    }

    async fn start(&mut self) -> Result<()> {
        let token = CancellationToken::new();
        *self.shared.op.lock() = token.clone();
        let result = self.start_inner(&token).await;
        if let Err(e) = &result
            && !e.is_cancelled()
        {
            tracing::warn!("cannot start the core: {e}");
        }
        result
    }

    async fn start_inner(&mut self, token: &CancellationToken) -> Result<()> {
        let config = self
            .desired
            .clone()
            .ok_or_else(|| CoreError::new(ErrorKind::CoreStartFailed, "no runtime configuration has been generated"))?;
        let mode = RunMode::Sidecar;
        self.set_core(CoreState::Starting { mode });

        let channel = self.deps.settings.get().core.channel;
        let binary = cancellable(token, self.deps.locator.resolve(channel)).await?;
        cancellable(token, self.deps.validator.check(&binary, &config.yaml)).await?;
        self.write_config(&config.yaml).await?;
        let controller = self.deps.controller.clone();
        tokio::task::spawn_blocking(move || controller.prepare()).await??;

        self.deps.output.begin(format!("starting {} {}", binary.path.display(), binary.version));
        let spec = SidecarSpec {
            binary: binary.path.clone(),
            home: self.deps.paths.mihomo_home(),
            config: self.deps.paths.runtime_config_file(),
            controller: &self.deps.controller,
        };
        let mut sidecar = Sidecar::spawn(spec, self.deps.output.clone()).await?;
        let version = match self.wait_ready(&mut sidecar, token).await {
            Ok(version) => version,
            Err(e) => {
                // 等进程完全退出：残留的进程退出时会删除新进程的 socket
                sidecar.stop().await;
                return Err(e);
            }
        };
        self.restore_selections(&config).await;

        let pid = sidecar.pid();
        self.state.send_modify(|s| {
            let s = Arc::make_mut(s);
            s.core = CoreState::Running { mode, pid, version: version.clone(), since: SystemTime::now() };
            s.core_version = Some(version);
            s.core_path = Some(binary.path.clone());
            s.channel = channel;
        });
        self.sidecar = Some(sidecar);
        self.binary = Some(binary);
        self.active = Some(config);
        Ok(())
    }

    /// 指数退避探测；日志中出现控制器监听的消息时立即重试
    async fn wait_ready(&self, sidecar: &mut Sidecar, token: &CancellationToken) -> Result<String> {
        let ready = sidecar.ready();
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
                info = sidecar.exited() => {
                    return Err(CoreError::new(
                        ErrorKind::CoreStartFailed,
                        format!("the core exited during startup ({})", info.description),
                    ));
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Err(CoreError::new(
                        ErrorKind::CoreStartFailed,
                        format!("the core did not become ready within {} seconds: {last_error}", READY_TIMEOUT.as_secs()),
                    ));
                }
                () = ready.notified() => backoff.reset(),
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
        tokio::task::spawn_blocking(move || cg_config::fs::write_atomic(&path, &data, false)).await??;
        Ok(())
    }

    async fn stop(&mut self, reason: StopReason) {
        self.retry_at = None;
        if matches!(reason, StopReason::User | StopReason::AppExit) {
            self.run_hook(reason).await;
        }
        if let Some(sidecar) = self.sidecar.take() {
            self.set_core(CoreState::Stopping);
            sidecar.stop().await;
        }
        self.active = None;
        self.set_core(CoreState::Stopped);
    }

    async fn on_unexpected_exit(&mut self, info: ExitInfo) {
        self.sidecar = None;
        self.active = None;
        let error =
            CoreError::new(ErrorKind::CoreCrashed, format!("the core exited unexpectedly ({})", info.description));
        tracing::warn!("{error}");
        self.record_crash(error).await;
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
        let strategy = match self.core() {
            CoreState::Failed { .. } => {
                self.desired = Some(config.clone());
                self.retry_failed().await
            }
            _ => match (self.sidecar.is_some(), self.active.clone()) {
                (true, Some(active)) => self.apply_running(active, config.clone()).await?,
                _ => {
                    self.desired = Some(config.clone());
                    ApplyStrategy::Deferred
                }
            },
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
                    // 下次启动时也要用新的配置
                    if let Err(e) = self.write_config(&config.yaml).await {
                        tracing::warn!("cannot write the runtime config: {e}");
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
        let binary = self.binary.clone().ok_or_else(|| CoreError::internal("running core without a binary"))?;
        self.set_core(CoreState::Reloading { mode: RunMode::Sidecar });
        if let Err(e) = self.deps.validator.check(&binary, &new.yaml).await {
            self.set_core(running);
            return Err(e);
        }
        let error = match self.load(&new.yaml).await {
            Ok(()) => {
                self.restore_selections(&new).await;
                self.loaded(new);
                self.set_core(running);
                return Ok(ApplyStrategy::Reload);
            }
            Err(e) => e,
        };
        tracing::warn!("reload failed, rolling back: {error}");
        match self.load(&old.yaml).await {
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

    async fn load(&self, yaml: &str) -> Result<()> {
        self.write_config(yaml).await?;
        self.client.reload_configs(&self.deps.paths.runtime_config_file(), true).await?;
        Ok(())
    }
}

async fn exited(sidecar: &mut Option<Sidecar>) -> ExitInfo {
    match sidecar {
        Some(sidecar) => sidecar.exited().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
