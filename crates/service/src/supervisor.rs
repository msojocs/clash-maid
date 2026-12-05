//! 内核监督（docs/03-service.md §6.3、§8 的 OwnerRegistry 与 CoreSupervisor）。
//!
//! 一个 actor 任务串行处理启动、停止、租约和意外退出，避免并发请求交错地操作同一个内核；
//! 状态快照通过 watch 发布，`GetStatus` 和读日志不经过 actor。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cm_service_ipc::{ControllerAddr, CoreChannel, ErrorCode, Event, Response, RunningCore, RuntimeBundle};
use tokio::sync::{mpsc, oneshot, watch};

use crate::check::{self, CheckError};
use crate::controller;
use crate::home::{self, WriteError};
use crate::layout::Layout;
use crate::logs::CoreLogs;
use crate::manifest::{Manifest, TrustedCore};
use crate::process::{CoreProcess, Exit, Spec};
use crate::users::UserId;

/// 所有者的最后一条租约断开后，等待重新连接的时间
pub const GRACE: Duration = Duration::from_secs(30);
const RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_RESTARTS: usize = 3;
/// 意外退出时随事件发送的最后几行输出
const LAST_LINES: usize = 20;
/// 启动失败时附在错误信息后的输出行数
const FAILURE_LINES: usize = 5;

pub type Failure = (ErrorCode, String);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub owner: Option<UserId>,
    /// 重启等待期间为 None
    pub core: Option<RunningCore>,
    /// 日志缓冲里是谁的内核的输出
    pub log_owner: Option<UserId>,
}

#[derive(Clone)]
pub struct Supervisor {
    tx: mpsc::UnboundedSender<Cmd>,
    snapshot: watch::Receiver<Snapshot>,
    logs: CoreLogs,
}

/// 一条 `Watch` 连接。drop 时释放租约
pub struct Lease {
    id: u64,
    pub events: mpsc::UnboundedReceiver<Event>,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::WatchClosed { id: self.id });
    }
}

enum Cmd {
    Start { user: UserId, channel: CoreChannel, bundle: RuntimeBundle, force: bool, reply: Reply },
    Stage { user: UserId, bundle: RuntimeBundle, reply: Reply },
    Stop { user: UserId, reply: Reply },
    WatchOpened { user: UserId, events: mpsc::UnboundedSender<Event>, reply: oneshot::Sender<u64> },
    WatchClosed { id: u64 },
    Exited { token: u64, exit: Exit },
    RestartDue { token: u64 },
    GraceExpired { token: u64 },
    Shutdown { reply: oneshot::Sender<()> },
}

type Reply = oneshot::Sender<Result<Response, Failure>>;

impl Supervisor {
    pub fn new(layout: Layout, logs: CoreLogs, grace: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot) = watch::channel(Snapshot::default());
        let actor = Actor {
            layout,
            logs: logs.clone(),
            snapshot: snapshot_tx,
            tx: tx.downgrade(),
            grace,
            active: None,
            log_owner: None,
            watchers: HashMap::new(),
            grace_token: None,
            next_token: 0,
        };
        tokio::spawn(actor.run(rx));
        Self { tx, snapshot, logs }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.borrow().clone()
    }

    pub fn logs(&self) -> &CoreLogs {
        &self.logs
    }

    pub async fn start(
        &self,
        user: UserId,
        channel: CoreChannel,
        bundle: RuntimeBundle,
        force: bool,
    ) -> Result<Response, Failure> {
        self.call(|reply| Cmd::Start { user, channel, bundle, force, reply }).await
    }

    pub async fn stage(&self, user: UserId, bundle: RuntimeBundle) -> Result<Response, Failure> {
        self.call(|reply| Cmd::Stage { user, bundle, reply }).await
    }

    pub async fn stop(&self, user: UserId) -> Result<Response, Failure> {
        self.call(|reply| Cmd::Stop { user, reply }).await
    }

    pub async fn watch(&self, user: UserId) -> Option<Lease> {
        let (events, rx) = mpsc::unbounded_channel();
        let (reply, id) = oneshot::channel();
        self.tx.send(Cmd::WatchOpened { user, events, reply }).ok()?;
        Some(Lease { id: id.await.ok()?, events: rx, tx: self.tx.clone() })
    }

    /// 停止内核并结束 actor
    pub async fn shutdown(&self) {
        let (reply, done) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown { reply }).is_ok() {
            let _ = done.await;
        }
    }

    async fn call(&self, make: impl FnOnce(Reply) -> Cmd) -> Result<Response, Failure> {
        let (reply, rx) = oneshot::channel();
        let stopping = || (ErrorCode::Internal, "the service is shutting down".to_owned());
        self.tx.send(make(reply)).map_err(|_| stopping())?;
        rx.await.map_err(|_| stopping())?
    }
}

struct Actor {
    layout: Layout,
    logs: CoreLogs,
    snapshot: watch::Sender<Snapshot>,
    tx: mpsc::WeakUnboundedSender<Cmd>,
    grace: Duration,
    active: Option<Active>,
    log_owner: Option<UserId>,
    watchers: HashMap<u64, (UserId, mpsc::UnboundedSender<Event>)>,
    /// 正在计时的宽限期
    grace_token: Option<u64>,
    next_token: u64,
}

/// 某个所有者的内核：运行中，或者在退避等待重启
struct Active {
    owner: UserId,
    channel: CoreChannel,
    version: String,
    home: PathBuf,
    controller: ControllerAddr,
    process: Option<CoreProcess>,
    /// 当前进程所用的可信内核文件，见 [`TrustedCore::pin`]
    pin: Option<std::fs::File>,
    since: u64,
    /// 当前进程（或者等待中的重启）的标识，过期的退出和重启消息据此忽略
    token: u64,
    restarts: VecDeque<Instant>,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Start { user, channel, bundle, force, reply } => {
                    let _ = reply.send(self.start(user, channel, bundle, force).await);
                }
                Cmd::Stage { user, bundle, reply } => {
                    let _ = reply.send(self.stage(&user, &bundle).await);
                }
                Cmd::Stop { user, reply } => {
                    let _ = reply.send(self.stop(&user).await);
                }
                Cmd::WatchOpened { user, events, reply } => {
                    let id = self.token();
                    self.watchers.insert(id, (user, events));
                    self.check_lease();
                    let _ = reply.send(id);
                }
                Cmd::WatchClosed { id } => {
                    self.watchers.remove(&id);
                    self.check_lease();
                }
                Cmd::Exited { token, exit } => self.exited(token, exit).await,
                Cmd::RestartDue { token } => self.restart(token).await,
                Cmd::GraceExpired { token } => {
                    if self.grace_token == Some(token) {
                        tracing::info!(
                            "the owner did not reconnect within {} seconds, stopping the core",
                            self.grace.as_secs()
                        );
                        self.stop_active().await;
                    }
                }
                Cmd::Shutdown { reply } => {
                    self.stop_active().await;
                    let _ = reply.send(());
                    return;
                }
            }
        }
        self.stop_active().await;
    }

    async fn start(
        &mut self,
        user: UserId,
        channel: CoreChannel,
        bundle: RuntimeBundle,
        force: bool,
    ) -> Result<Response, Failure> {
        if let Some(active) = &self.active
            && active.owner != user
            && !force
        {
            return Err((ErrorCode::OwnerBusy, "another user's core is running".into()));
        }
        // 新配置通过校验之前，不打扰正在运行的内核
        let core = self.trusted(channel)?;
        let home = home::prepare(&self.layout, &user).map_err(internal)?;
        let config = stage(&home, &bundle, &core).await?;

        if let Some(previous) = self.active.as_ref().map(|a| a.owner.clone()) {
            self.stop_active().await;
            if previous != user {
                tracing::info!(%previous, %user, "the core was taken over by another user");
                self.notify(&previous, &Event::TakenOver);
            }
        }
        if self.log_owner.as_ref() != Some(&user) {
            self.logs.clear();
            self.log_owner = Some(user.clone());
            // 先发布新的日志所有者，再产生新内核的输出
            self.publish();
        }
        let controller = controller::prepare(&self.layout, &user).map_err(internal)?;
        let mut active = Active {
            owner: user,
            channel,
            version: core.version.clone(),
            home,
            controller: controller.clone(),
            process: None,
            pin: None,
            since: 0,
            token: 0,
            restarts: VecDeque::new(),
        };
        let pid = self.spawn(&mut active, core, &config).await.map_err(|e| (ErrorCode::SpawnFailed, e))?;
        let version = active.version.clone();
        self.active = Some(active);
        self.publish();
        self.check_lease();
        Ok(Response::Started { pid, controller, core_version: version })
    }

    async fn stage(&mut self, user: &UserId, bundle: &RuntimeBundle) -> Result<Response, Failure> {
        let (home, channel) = match &self.active {
            None => return Err((ErrorCode::NotRunning, "the core is not running".into())),
            Some(active) if active.owner != *user => {
                return Err((ErrorCode::OwnerBusy, "another user's core is running".into()));
            }
            Some(active) => (active.home.clone(), active.channel),
        };
        let core = self.trusted(channel)?;
        let config = stage(&home, bundle, &core).await?;
        Ok(Response::Staged { config_path: config.to_string_lossy().into_owned() })
    }

    async fn stop(&mut self, user: &UserId) -> Result<Response, Failure> {
        if let Some(active) = &self.active
            && active.owner != *user
        {
            return Err((ErrorCode::OwnerBusy, "another user's core is running".into()));
        }
        self.stop_active().await;
        Ok(Response::Ok)
    }

    async fn stop_active(&mut self) {
        self.grace_token = None;
        if let Some(active) = self.active.take() {
            if let Some(process) = active.process {
                process.stop().await;
            }
            self.publish();
        }
    }

    fn trusted(&self, channel: CoreChannel) -> Result<TrustedCore, Failure> {
        let manifest = Manifest::load(&self.layout).map_err(internal)?;
        manifest.verify(&self.layout, channel).map_err(|e| (ErrorCode::UntrustedCore, e))
    }

    /// 启动进程并等控制器就绪；失败时附上内核最后几行输出
    async fn spawn(&mut self, active: &mut Active, core: TrustedCore, config: &std::path::Path) -> Result<u32, String> {
        let first_line = self.logs.next_seq();
        let spec = Spec {
            binary: &core.path,
            home: &active.home,
            config,
            controller: &active.controller,
            owner: &active.owner,
        };
        let mut process = CoreProcess::spawn(&spec, &self.logs)
            .await
            .map_err(|e| format!("cannot start {}: {e}", core.path.display()))?;
        if let Err(e) = process.wait_ready(&active.controller).await {
            process.stop().await;
            let (lines, _) = self.logs.since(first_line, u32::MAX);
            let tail: Vec<&str> = lines.iter().rev().take(FAILURE_LINES).rev().map(|l| l.line.as_str()).collect();
            return Err(if tail.is_empty() { e } else { format!("{e}\n{}", tail.join("\n")) });
        }
        let token = self.token();
        let exit = process.exit_signal();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let exit = exit.await;
            if let Some(tx) = tx.upgrade() {
                let _ = tx.send(Cmd::Exited { token, exit });
            }
        });
        let pid = process.pid();
        active.version = core.version;
        active.process = Some(process);
        active.pin = Some(core.pin);
        active.since = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        active.token = token;
        Ok(pid)
    }

    async fn exited(&mut self, token: u64, exit: Exit) {
        let Some(active) = &mut self.active else { return };
        if active.token != token || exit.requested {
            return;
        }
        tracing::warn!(owner = %active.owner, "the core exited unexpectedly: {}", exit.description);
        active.process = None;
        self.core_down(exit.code);
    }

    /// 内核意外退出或重启失败：在限额内按退避重启，否则放弃并通知所有者
    fn core_down(&mut self, code: Option<i32>) {
        let token = self.token();
        let Some(active) = &mut self.active else { return };
        let now = Instant::now();
        active.restarts.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
        let restarting = active.restarts.len() < MAX_RESTARTS;
        let owner = active.owner.clone();
        if restarting {
            let delay = Duration::from_secs(1 << active.restarts.len());
            active.restarts.push_back(now);
            active.token = token;
            self.schedule(delay, Cmd::RestartDue { token });
        } else {
            tracing::warn!(%owner, "the core keeps exiting, giving up");
            self.active = None;
            self.grace_token = None;
        }
        self.publish();
        self.notify(&owner, &Event::CoreExited { code, last_lines: self.logs.tail(LAST_LINES), restarting });
    }

    async fn restart(&mut self, token: u64) {
        let Some(mut active) = self.active.take() else { return };
        if active.token != token || active.process.is_some() {
            self.active = Some(active);
            return;
        }
        let config = active.home.join(home::CONFIG);
        let result = match self.trusted(active.channel) {
            Ok(core) => self.spawn(&mut active, core, &config).await,
            Err((_, e)) => Err(e),
        };
        let owner = active.owner.clone();
        self.active = Some(active);
        match result {
            Ok(pid) => {
                tracing::info!(%owner, pid, "the core was restarted");
                self.publish();
                self.notify(&owner, &Event::CoreRestarted { pid });
            }
            Err(e) => {
                tracing::warn!(%owner, "cannot restart the core: {e}");
                self.core_down(None);
            }
        }
    }

    /// 所有者没有任何 `Watch` 连接时开始宽限期计时，重新连上时取消
    fn check_lease(&mut self) {
        let Some(active) = &self.active else {
            self.grace_token = None;
            return;
        };
        if self.watchers.values().any(|(user, _)| *user == active.owner) {
            self.grace_token = None;
        } else if self.grace_token.is_none() {
            let token = self.token();
            self.grace_token = Some(token);
            self.schedule(self.grace, Cmd::GraceExpired { token });
        }
    }

    fn notify(&mut self, user: &UserId, event: &Event) {
        self.watchers.retain(|_, (u, events)| u != user || events.send(event.clone()).is_ok());
    }

    fn publish(&self) {
        let active = self.active.as_ref();
        let core = active.and_then(|a| {
            a.process.as_ref().map(|p| RunningCore {
                pid: p.pid(),
                channel: a.channel,
                version: a.version.clone(),
                since: a.since,
            })
        });
        self.snapshot.send_replace(Snapshot {
            owner: active.map(|a| a.owner.clone()),
            core,
            log_owner: self.log_owner.clone(),
        });
    }

    fn schedule(&self, delay: Duration, cmd: Cmd) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(tx) = tx.upgrade() {
                let _ = tx.send(cmd);
            }
        });
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }
}

/// 写入 bundle 并用可信内核校验，通过后换成正式的配置文件
async fn stage(home: &std::path::Path, bundle: &RuntimeBundle, core: &TrustedCore) -> Result<PathBuf, Failure> {
    let check_path = home::write(home, bundle, home::CHECK).map_err(|e| match e {
        WriteError::Invalid(e) => (ErrorCode::InvalidBundle, e.to_string()),
        WriteError::Io(e) => internal(e),
    })?;
    if let Err(e) = check::check(&core.path, home, &check_path).await {
        let _ = std::fs::remove_file(&check_path);
        return Err(match e {
            CheckError::Invalid(message) => (ErrorCode::ConfigInvalid, message),
            CheckError::Spawn(message) => (ErrorCode::SpawnFailed, message),
        });
    }
    let config = home.join(home::CONFIG);
    std::fs::rename(&check_path, &config).map_err(internal)?;
    Ok(config)
}

fn internal(e: impl std::fmt::Display) -> Failure {
    (ErrorCode::Internal, e.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testutil::{self, bundle, wait_until};

    fn texts(logs: &CoreLogs) -> Vec<String> {
        logs.since(0, u32::MAX).0.into_iter().map(|l| l.line).collect()
    }

    #[tokio::test]
    async fn enforces_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let layout = testutil::layout_with_core(dir.path()).await;
        let (a, b) = (UserId::from_uid(1000), UserId::from_uid(1001));
        let _controllers = (testutil::controller(&layout, &a), testutil::controller(&layout, &b));
        let sup = Supervisor::new(layout.clone(), CoreLogs::default(), Duration::from_secs(60));
        let mut lease = sup.watch(a.clone()).await.unwrap();

        let Ok(Response::Started { pid, controller, core_version }) =
            sup.start(a.clone(), CoreChannel::Stable, bundle("name: a\n"), false).await
        else {
            panic!("not started");
        };
        assert_eq!((controller, core_version.as_str()), (layout.controller(&a), "v1.2.3"));
        let snapshot = sup.snapshot();
        assert_eq!((snapshot.owner.as_ref(), snapshot.log_owner.as_ref()), (Some(&a), Some(&a)));
        assert_eq!(snapshot.core.map(|c| c.pid), Some(pid));

        // 新配置无效时不影响正在运行的内核
        let e = sup.start(a.clone(), CoreChannel::Stable, bundle("bad: 1\n"), false).await.unwrap_err();
        assert_eq!(e, (ErrorCode::ConfigInvalid, "bad config".into()));
        let e = sup.start(a.clone(), CoreChannel::Alpha, bundle("name: a\n"), false).await.unwrap_err();
        assert_eq!(e.0, ErrorCode::UntrustedCore);
        assert_eq!(sup.snapshot().core.map(|c| c.pid), Some(pid));

        let Ok(Response::Staged { config_path }) = sup.stage(a.clone(), bundle("name: a2\n")).await else {
            panic!("not staged");
        };
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), "name: a2\n");
        assert!(config_path.ends_with("config.yaml"));

        // 其他用户不能操作，除非强制接管
        for e in [
            sup.stage(b.clone(), bundle("name: b\n")).await,
            sup.stop(b.clone()).await,
            sup.start(b.clone(), CoreChannel::Stable, bundle("name: b\n"), false).await,
        ] {
            assert_eq!(e.unwrap_err().0, ErrorCode::OwnerBusy);
        }
        wait_until(|| texts(sup.logs()).contains(&"running name: a".to_owned())).await;
        let started = sup.start(b.clone(), CoreChannel::Stable, bundle("name: b\n"), true).await;
        assert!(matches!(started, Ok(Response::Started { .. })));
        assert_eq!(lease.events.recv().await, Some(Event::TakenOver));
        let snapshot = sup.snapshot();
        assert_eq!((snapshot.owner.as_ref(), snapshot.log_owner.as_ref()), (Some(&b), Some(&b)));
        // 上一个所有者的输出已经清掉
        wait_until(|| texts(sup.logs()) == ["running name: b"]).await;

        assert_eq!(sup.stop(a.clone()).await.unwrap_err().0, ErrorCode::OwnerBusy);
        assert_eq!(sup.stop(b.clone()).await, Ok(Response::Ok));
        assert_eq!(sup.stop(a.clone()).await, Ok(Response::Ok));
        assert_eq!(sup.snapshot().owner, None);
        assert_eq!(sup.stage(b, bundle("name: b\n")).await.unwrap_err().0, ErrorCode::NotRunning);
        sup.shutdown().await;
    }

    /// 设置 `CG_TEST_MIHOMO=<mihomo 路径>` 时用真实的 mihomo 测试，否则跳过
    #[tokio::test]
    async fn runs_the_real_core() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let Some(binary) = std::env::var_os("CG_TEST_MIHOMO") else {
            eprintln!("CG_TEST_MIHOMO is not set, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(dir.path());
        let binary = std::path::Path::new(&binary);
        let sha = crate::manifest::sha256_file(binary).unwrap();
        crate::manifest::install(&layout, CoreChannel::Stable, binary, &sha).await.unwrap();
        // SAFETY: 没有前置条件
        let me = UserId::from_uid(unsafe { libc::geteuid() });
        let logs = CoreLogs::default();
        let sup = Supervisor::new(layout, logs.clone(), Duration::from_secs(60));

        let e = sup.start(me.clone(), CoreChannel::Stable, bundle("rules: [BOGUS]\n"), false).await.unwrap_err();
        assert_eq!(e.0, ErrorCode::ConfigInvalid, "{}", e.1);
        // 不监听任何代理端口，只有控制器
        let config = bundle("mode: direct\nlog-level: info\n");
        let started = sup.start(me.clone(), CoreChannel::Stable, config, false).await;
        let Ok(Response::Started { pid, controller: ControllerAddr::Unix(path), core_version }) = started else {
            panic!("{started:?}\n{}", logs.tail(20).join("\n"));
        };
        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        stream.write_all(b"GET /version HTTP/1.0\r\nHost: mihomo\r\n\r\n").await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.contains(" 200 ") && response.contains(&core_version), "{response}");
        // 服务退出时内核随之停止
        sup.shutdown().await;
        // SAFETY: 只探测进程是否存在
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, -1);
    }

    #[tokio::test]
    async fn restarts_and_expires_leases() {
        let dir = tempfile::tempdir().unwrap();
        let layout = testutil::layout_with_core(dir.path()).await;
        let a = UserId::from_uid(1000);
        let _controller = testutil::controller(&layout, &a);
        let sup = Supervisor::new(layout.clone(), CoreLogs::default(), Duration::from_millis(300));
        let mut lease = sup.watch(a.clone()).await.unwrap();
        let Ok(Response::Started { pid, .. }) =
            sup.start(a.clone(), CoreChannel::Stable, bundle("x: 1\n"), false).await
        else {
            panic!("not started");
        };

        std::fs::write(layout.owner_home(&a).join("crash"), "").unwrap();
        let Some(Event::CoreExited { code, last_lines, restarting }) = lease.events.recv().await else {
            panic!("no exit event");
        };
        assert_eq!((code, restarting), (Some(2), true));
        assert_eq!(last_lines.last().map(String::as_str), Some("boom"));
        assert_eq!(sup.snapshot().core, None);
        assert_eq!(sup.snapshot().owner.as_ref(), Some(&a));
        let Some(Event::CoreRestarted { pid: restarted }) = lease.events.recv().await else {
            panic!("no restart event");
        };
        assert_ne!(restarted, pid);
        assert_eq!(sup.snapshot().core.map(|c| c.pid), Some(restarted));

        // 租约断开后宽限期内重新连上，内核继续运行
        drop(lease);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let lease = sup.watch(a.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(sup.snapshot().core.is_some());
        // 超过宽限期则停止
        drop(lease);
        wait_until(|| sup.snapshot().owner.is_none()).await;
        sup.shutdown().await;
    }
}
