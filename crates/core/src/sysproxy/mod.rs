//! 系统代理（docs/07-platform.md §2）：按设置和内核状态接管、恢复系统代理，PAC 服务和守护。
//!
//! 开关打开时，内核运行（含重载）就写入，停止或失败就恢复；启动、停止、崩溃后等待重启这些短暂状态保持不动，
//! 重启内核时不会反复改系统设置。接管前的系统设置和写入的设置记在 state.yaml 的 `sysproxy` 中，
//! 先记录再写入，异常退出后下次启动也能恢复（§2.6）。
//!
//! 读写系统设置都是阻塞调用，放在 `spawn_blocking` 中执行。

mod pac;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cg_config::settings::SysProxySettings;
use cg_config::state::{SavedProxy, SysProxyRecord};
use cg_config::{AppSettings, AppState, ConfigStore, Effects};
use cg_platform::sysproxy::{self as os, OsProxyState, ProxyBackend, SystemProxy};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_yaml_ng::Value;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

pub use self::pac::PORT_PLACEHOLDER;
use self::pac::PacServer;
use crate::core::manager::{CoreState, RunState, StopHook, StopReason};
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::{CoreEvent, Notice, NoticeLevel};
use crate::runtime::RuntimeConfig;
use crate::settings::EffectHandler;

/// 1 分钟内被改掉超过 5 次就暂停守护（§2.5）
const TAMPER_WINDOW: Duration = Duration::from_secs(60);
const TAMPER_LIMIT: usize = 5;
/// 守护因为被反复修改而暂停时发出的提示
pub const CONTENDED_NOTICE: &str = "notice.sysproxy_contended";

/// 探测平台实现，在后台线程中调用一次
pub type Detect = Box<dyn FnOnce() -> Arc<dyn SystemProxy> + Send>;

pub struct SysProxyDeps {
    /// 通常是 [`cg_platform::sysproxy::detect`]
    pub detect: Detect,
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub state: Arc<ConfigStore<AppState>>,
    pub core: watch::Receiver<Arc<RunState>>,
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    pub events: broadcast::Sender<CoreEvent>,
}

/// 供界面显示的状态
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SysProxyStatus {
    /// 平台实现，探测完成前为 None
    pub backend: Option<ProxyBackend>,
    /// 当前桌面环境会读取系统代理设置，为 false 时开关旁边要提示（§2.2）
    pub honored: bool,
    /// 本应用写入的系统设置，没有接管时为 None
    pub applied: Option<OsProxyState>,
    /// mixed 和 http 端口都关闭了，无法开启
    pub no_port: bool,
    /// 系统设置被反复修改，本次运行暂停守护
    pub guard_paused: bool,
    /// 最近一次读写系统设置失败的原因，成功后清除
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct SysProxyService {
    tx: mpsc::UnboundedSender<Command>,
    status: watch::Receiver<SysProxyStatus>,
    shared: Arc<Shared>,
}

struct Shared {
    proxy: OnceLock<Arc<dyn SystemProxy>>,
    state: Arc<ConfigStore<AppState>>,
    /// 读写系统设置期间持有，紧急恢复和 actor 不会同时写
    io: Mutex<()>,
    /// 应用正在退出，不再接管
    exiting: AtomicBool,
}

enum Command {
    Sync(oneshot::Sender<Result<()>>),
    Guard(oneshot::Sender<Result<()>>),
    /// 内核停止前恢复系统设置；`exit` 表示应用退出，之后不再接管
    Release {
        exit: bool,
        reply: oneshot::Sender<()>,
    },
}

impl SysProxyService {
    pub fn spawn(rt: &Handle, deps: SysProxyDeps) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (status_tx, status) = watch::channel(SysProxyStatus::default());
        let shared = Arc::new(Shared {
            proxy: OnceLock::new(),
            state: deps.state.clone(),
            io: Mutex::new(()),
            exiting: AtomicBool::new(false),
        });
        rt.spawn(run(deps, shared.clone(), status_tx, rx));
        Self { tx, status, shared }
    }

    pub fn status(&self) -> watch::Receiver<SysProxyStatus> {
        self.status.clone()
    }

    /// 按当前的设置和内核状态重新计算，需要时写入或恢复
    pub async fn sync(&self) -> Result<()> {
        self.request(Command::Sync).await
    }

    /// 紧急退出时（docs/07-platform.md §8.2）在当前线程同步恢复系统设置，之后不再接管。
    /// 不修改 state.yaml，下次启动时自检发现系统设置已经不指向本应用，会清除记录。
    pub fn restore_blocking(&self) -> Result<()> {
        self.shared.exiting.store(true, Ordering::SeqCst);
        let Some(proxy) = self.shared.proxy.get() else { return Ok(()) };
        let Some(record) = self.shared.state.get().sysproxy.clone() else { return Ok(()) };
        let _io = self.shared.io.lock();
        restore_os(proxy.as_ref(), &record).map(drop).map_err(proxy_error)
    }

    /// 重新开始守护（包括被反复修改而暂停之后），并立即检查一次
    pub async fn resume_guard(&self) -> Result<()> {
        self.request(Command::Guard).await
    }

    async fn request(&self, command: fn(oneshot::Sender<Result<()>>) -> Command) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(command(tx)).map_err(|_| CoreError::cancelled())?;
        rx.await.unwrap_or_else(|_| Err(CoreError::cancelled()))
    }
}

/// SYSPROXY、PAC_SERVER：重新同步；SYSPROXY_GUARD：重新开始守护
impl EffectHandler for SysProxyService {
    fn run(&self, effect: Effects) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if effect == Effects::SYSPROXY_GUARD { self.resume_guard().await } else { self.sync().await }
        })
    }
}

/// 用户停止内核、应用退出、内核失败时恢复系统设置；重启内核时不动
impl StopHook for SysProxyService {
    fn before_stop(&self, reason: StopReason) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if reason == StopReason::Restart {
                return;
            }
            let (reply, done) = oneshot::channel();
            if self.tx.send(Command::Release { exit: reason == StopReason::AppExit, reply }).is_ok() {
                let _ = done.await;
            }
        })
    }
}

/// 内核状态对系统代理的意义
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// 运行或重载中：可以接管
    Active,
    /// 停止或失败：恢复
    Inactive,
    /// 启动、停止中、崩溃后等待重启：保持不动
    Transient,
}

fn phase(core: &CoreState) -> Phase {
    match core {
        CoreState::Running { .. } | CoreState::Reloading { .. } => Phase::Active,
        CoreState::Stopped | CoreState::Failed { .. } => Phase::Inactive,
        CoreState::Starting { .. } | CoreState::Stopping | CoreState::Crashed { .. } => Phase::Transient,
    }
}

/// 写入系统的代理端口：优先 mixed 端口，它同时接受 SOCKS5
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Endpoint {
    port: u16,
    mixed: bool,
}

fn endpoint(config: &RuntimeConfig) -> Option<Endpoint> {
    let port = config.proxy_port()?;
    let mixed = config.config.get("mixed-port").and_then(Value::as_u64) == Some(u64::from(port));
    Some(Endpoint { port, mixed })
}

#[derive(Default)]
struct Guard {
    due: Option<Instant>,
    /// 最近 1 分钟内发现被改掉的时间
    tampers: Vec<Instant>,
    paused: bool,
}

impl Guard {
    /// 记录一次篡改，超过限度时暂停并返回 true
    fn tampered(&mut self, now: Instant) -> bool {
        self.tampers.retain(|at| now.duration_since(*at) < TAMPER_WINDOW);
        self.tampers.push(now);
        if self.tampers.len() > TAMPER_LIMIT {
            self.paused = true;
        }
        self.paused
    }
}

struct Actor {
    proxy: Arc<dyn SystemProxy>,
    shared: Arc<Shared>,
    settings: Arc<ConfigStore<AppSettings>>,
    state: Arc<ConfigStore<AppState>>,
    events: broadcast::Sender<CoreEvent>,
    status: watch::Sender<SysProxyStatus>,
    phase: Phase,
    endpoint: Option<Endpoint>,
    no_port: bool,
    pac: Option<PacServer>,
    guard: Guard,
    error: Option<String>,
}

async fn run(
    deps: SysProxyDeps,
    shared: Arc<Shared>,
    status: watch::Sender<SysProxyStatus>,
    mut rx: mpsc::UnboundedReceiver<Command>,
) {
    let SysProxyDeps { detect, settings, state, mut core, mut config, events } = deps;
    let proxy = match tokio::task::spawn_blocking(detect).await {
        Ok(proxy) => proxy,
        Err(e) => {
            tracing::error!("cannot detect the system proxy backend: {e}");
            return;
        }
    };
    tracing::info!(backend = ?proxy.backend(), honored = proxy.honored(), "system proxy backend detected");
    let _ = shared.proxy.set(proxy.clone());
    let mut actor = Actor {
        proxy,
        shared,
        settings,
        state,
        events,
        status,
        phase: phase(&core.borrow_and_update().core),
        endpoint: None,
        no_port: false,
        pac: None,
        guard: Guard::default(),
        error: None,
    };
    let current = config.borrow_and_update().clone();
    actor.observe_config(current.as_deref());
    let result = actor.check_previous().await;
    actor.report(result).await;

    let (mut core_open, mut config_open) = (true, true);
    loop {
        // 先看端口再看内核状态，最后处理命令：命令总是按最新的状态计算
        tokio::select! {
            biased;
            changed = config.changed(), if config_open => {
                if changed.is_err() {
                    config_open = false;
                    continue;
                }
                let current = config.borrow_and_update().clone();
                if actor.observe_config(current.as_deref()) {
                    let result = actor.reconcile().await;
                    actor.report(result).await;
                } else {
                    actor.publish();
                }
            }
            changed = core.changed(), if core_open => {
                if changed.is_err() {
                    core_open = false;
                    continue;
                }
                let phase = phase(&core.borrow_and_update().core);
                if phase != actor.phase {
                    actor.phase = phase;
                    let result = actor.reconcile().await;
                    actor.report(result).await;
                }
            }
            command = rx.recv() => match command {
                Some(command) => actor.handle(command).await,
                None => break,
            },
            () = sleep_until(actor.guard.due) => actor.check_guard().await,
        }
    }
    if let Some(server) = actor.pac.take() {
        server.stop().await;
    }
}

impl Actor {
    async fn handle(&mut self, command: Command) {
        match command {
            Command::Sync(reply) => {
                let result = self.reconcile().await;
                self.finish(&result).await;
                let _ = reply.send(result);
            }
            Command::Guard(reply) => {
                // 守护不需要时 schedule_guard 会清掉
                self.guard = Guard { due: Some(Instant::now()), ..Guard::default() };
                self.finish(&Ok(())).await;
                let _ = reply.send(Ok(()));
            }
            Command::Release { exit, reply } => {
                if exit {
                    self.shared.exiting.store(true, Ordering::SeqCst);
                }
                let result = self.restore().await;
                if let Err(e) = &result {
                    tracing::warn!("cannot restore the system proxy: {e}");
                }
                self.finish(&result).await;
                let _ = reply.send(());
            }
        }
    }

    /// 内部触发（内核状态、端口变化、启动自检）的结果：失败时通知用户，同样的错误只通知一次
    async fn report(&mut self, result: Result<()>) {
        let previous = self.error.clone();
        self.finish(&result).await;
        if let Err(e) = result {
            tracing::warn!("cannot update the system proxy: {e}");
            if previous != self.error {
                self.notify(NoticeLevel::Warning, "notice.sysproxy_failed", e.to_string());
            }
        }
    }

    /// 写入或恢复之后：调整 PAC 服务和守护，发布状态
    async fn finish(&mut self, result: &Result<()>) {
        self.error = result.as_ref().err().map(ToString::to_string);
        self.update_pac_server().await;
        self.schedule_guard();
        self.publish();
    }

    fn exiting(&self) -> bool {
        self.shared.exiting.load(Ordering::SeqCst)
    }

    /// 返回端口是否变化
    fn observe_config(&mut self, config: Option<&RuntimeConfig>) -> bool {
        self.no_port = config.is_some_and(|c| c.proxy_port().is_none());
        let endpoint = config.and_then(endpoint);
        std::mem::replace(&mut self.endpoint, endpoint) != endpoint
    }

    async fn reconcile(&mut self) -> Result<()> {
        let settings = self.settings.get();
        let sp = &settings.system_proxy;
        if !sp.enable || self.exiting() {
            return self.restore().await;
        }
        if self.proxy.backend() == ProxyBackend::Unsupported {
            return Err(CoreError::new(
                ErrorKind::Unsupported,
                "the desktop environment has no supported proxy settings",
            ));
        }
        match (self.phase, self.endpoint) {
            (Phase::Transient, _) => Ok(()),
            (Phase::Active, Some(endpoint)) => {
                let want = self.desired(sp, endpoint).await?;
                self.take_over(want).await
            }
            (Phase::Inactive, _) | (Phase::Active, None) => self.restore().await,
        }
    }

    async fn desired(&mut self, sp: &SysProxySettings, endpoint: Endpoint) -> Result<OsProxyState> {
        if !sp.pac {
            let server = os::manual_server(&sp.host, endpoint.port, endpoint.mixed);
            return Ok(OsProxyState::manual(server, os::bypass_list(&sp.bypass, sp.use_default_bypass)));
        }
        let server = self.pac_server().await?;
        Ok(OsProxyState::pac(server.set_script(&sp.pac_content, endpoint.port)))
    }

    /// 写入 `want`。第一次接管前读取系统原来的设置；先记录再写入，写入失败时还原记录。
    async fn take_over(&mut self, want: OsProxyState) -> Result<()> {
        let record = self.state.get().sysproxy.clone();
        let prev = match &record {
            Some(r) if from_saved(&r.applied) == want => return Ok(()),
            Some(r) => r.prev.clone(),
            None => to_saved(&self.read().await?),
        };
        let next = SysProxyRecord { prev, applied: to_saved(&want) };
        self.state.update(move |s| s.sysproxy = Some(next)).await?;
        if let Err(e) = self.write(want).await {
            if let Err(e) = self.state.update(move |s| s.sysproxy = record).await {
                tracing::warn!("cannot save the system proxy record: {e}");
            }
            return Err(e);
        }
        tracing::info!("system proxy set");
        Ok(())
    }

    /// 系统设置仍然指向本应用时恢复为接管前的设置，然后清除记录
    async fn restore(&mut self) -> Result<()> {
        let Some(record) = self.state.get().sysproxy.clone() else { return Ok(()) };
        if self.blocking(move |proxy| restore_os(proxy, &record)).await? {
            tracing::info!("system proxy restored");
        } else {
            tracing::info!("the system proxy no longer points to us, leaving it as is");
        }
        self.state.update(|s| s.sysproxy = None).await?;
        Ok(())
    }

    /// 启动自检（§2.6）：上次退出时没有恢复系统代理。开关打开、内核即将启动时保持不动，由正常流程接管。
    async fn check_previous(&mut self) -> Result<()> {
        let Some(record) = self.state.get().sysproxy.clone() else { return Ok(()) };
        if !self.read().await?.still_points_to(&from_saved(&record.applied)) {
            self.state.update(|s| s.sysproxy = None).await?;
            return Ok(());
        }
        if self.settings.get().system_proxy.enable && self.state.get().running {
            tracing::info!("keeping the system proxy left by the last run until the core is ready");
            return Ok(());
        }
        tracing::info!("restoring the system proxy left by the last run");
        self.restore().await
    }

    /// 运行中的 PAC 服务，没有时启动：优先用上次的端口，换了端口要记下来，保证 URL 稳定
    async fn pac_server(&mut self) -> Result<&PacServer> {
        let server = match self.pac.take() {
            Some(server) => server,
            None => {
                let preferred = self.state.get().pac_port;
                let server = PacServer::bind(preferred)
                    .await
                    .map_err(|e| CoreError::from(e).context("starting the PAC server"))?;
                let port = server.port();
                tracing::info!(port, "PAC server started");
                if preferred != Some(port) {
                    self.state.update(move |s| s.pac_port = Some(port)).await?;
                }
                server
            }
        };
        Ok(self.pac.insert(server))
    }

    /// 系统设置指向 PAC 服务期间（包括内核重启、上次异常退出留下的设置）PAC 服务保持运行
    async fn update_pac_server(&mut self) {
        let pointed = self.state.get().sysproxy.as_ref().is_some_and(|r| r.applied.pac);
        if pointed {
            if let Err(e) = self.pac_server().await {
                tracing::warn!("{e}");
            }
            // 内核还没就绪时没有脚本，请求返回 503
            if let (Some(server), Some(endpoint)) = (&self.pac, self.endpoint) {
                server.set_script(&self.settings.get().system_proxy.pac_content, endpoint.port);
            }
        } else if let Some(server) = self.pac.take() {
            server.stop().await;
            tracing::info!("PAC server stopped");
        }
    }

    /// 已经在计时的不重新开始，频繁同步不会推迟检查
    fn schedule_guard(&mut self) {
        let settings = self.settings.get();
        let sp = &settings.system_proxy;
        let active = self.state.get().sysproxy.is_some();
        if !(sp.enable && sp.guard && active) || self.guard.paused || self.exiting() {
            self.guard.due = None;
        } else if self.guard.due.is_none() {
            self.guard.due = Some(Instant::now() + Duration::from_secs(sp.guard_interval.max(1).into()));
        }
    }

    async fn check_guard(&mut self) {
        self.guard.due = None;
        if let Some(record) = self.state.get().sysproxy.clone() {
            let want = from_saved(&record.applied);
            match self.read().await {
                Ok(current) if current.equivalent(&want) => {}
                Ok(current) if self.guard.tampered(Instant::now()) => {
                    tracing::warn!(?current, "the system proxy keeps being changed, pausing the guard");
                    self.notify(NoticeLevel::Warning, CONTENDED_NOTICE, String::new());
                }
                Ok(current) => {
                    tracing::warn!(?current, "the system proxy was changed by another program, writing it again");
                    if let Err(e) = self.write(want).await {
                        tracing::warn!("cannot write the system proxy: {e}");
                    }
                }
                Err(e) => tracing::debug!("cannot read the system proxy: {e}"),
            }
        }
        self.schedule_guard();
        self.publish();
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn SystemProxy) -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let (proxy, shared) = (self.proxy.clone(), self.shared.clone());
        tokio::task::spawn_blocking(move || {
            let _io = shared.io.lock();
            f(proxy.as_ref())
        })
        .await?
        .map_err(proxy_error)
    }

    async fn read(&self) -> Result<OsProxyState> {
        self.blocking(|proxy| proxy.read()).await
    }

    /// 应用退出之后不再写入，避免覆盖紧急恢复的结果
    async fn write(&self, state: OsProxyState) -> Result<()> {
        let shared = self.shared.clone();
        self.blocking(move |proxy| {
            if shared.exiting.load(Ordering::SeqCst) {
                return Err(io::Error::other("the application is exiting"));
            }
            proxy.write(&state)
        })
        .await
    }

    fn notify(&self, level: NoticeLevel, key: &'static str, detail: String) {
        let _ = self.events.send(CoreEvent::Notice(Notice::new(level, key, detail)));
    }

    fn publish(&self) {
        let status = SysProxyStatus {
            backend: Some(self.proxy.backend()),
            honored: self.proxy.honored(),
            applied: self.state.get().sysproxy.as_ref().map(|r| from_saved(&r.applied)),
            no_port: self.no_port,
            guard_paused: self.guard.paused,
            error: self.error.clone(),
        };
        self.status.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });
    }
}

/// 系统设置仍然指向 `record.applied` 时写回接管前的设置，返回是否写入
fn restore_os(proxy: &dyn SystemProxy, record: &SysProxyRecord) -> io::Result<bool> {
    if !proxy.read()?.still_points_to(&from_saved(&record.applied)) {
        return Ok(false);
    }
    let prev = from_saved(&record.prev);
    // 原来的设置指向本机，多半是另一个已经退出的代理客户端留下的，恢复它只会断网
    let target =
        if prev.is_loopback() { OsProxyState { manual: false, pac: false, auto_detect: false, ..prev } } else { prev };
    proxy.write(&target)?;
    Ok(true)
}

fn proxy_error(e: io::Error) -> CoreError {
    let kind = if e.kind() == io::ErrorKind::Unsupported { ErrorKind::Unsupported } else { ErrorKind::SystemProxy };
    CoreError::with_source(kind, format!("system proxy: {e}"), e)
}

fn to_saved(state: &OsProxyState) -> SavedProxy {
    SavedProxy {
        manual: state.manual,
        server: state.server.clone(),
        bypass: state.bypass.clone(),
        pac: state.pac,
        pac_url: state.pac_url.clone(),
        auto_detect: state.auto_detect,
    }
}

fn from_saved(saved: &SavedProxy) -> OsProxyState {
    OsProxyState {
        manual: saved.manual,
        server: saved.server.clone(),
        bypass: saved.bypass.clone(),
        pac: saved.pac,
        pac_url: saved.pac_url.clone(),
        auto_detect: saved.auto_detect,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
