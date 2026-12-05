//! IPC 服务端（docs/03-service.md §6、§8 IpcServer）：接受连接、握手、识别调用方，然后逐个处理请求。
//! `Watch` 请求把连接变成事件流，连接本身就是租约。

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cm_service_ipc::{
    Connection, CoreChannel, ErrorCode, IpcError, Owner, PROTOCOL_VERSION, Request, Response, RuntimeBundle,
    ServiceStatus,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::check;
use crate::home;
use crate::layout::Layout;
use crate::manifest::Manifest;
use crate::supervisor::{Failure, Lease, Snapshot, Supervisor};
use crate::users::{AllowedUsers, UserId};

/// 同时处理的连接数上限，超过时直接断开新连接
const MAX_CONNECTIONS: usize = 64;
/// 每个用户同时的连接数上限：应用通常只有两三条连接，一个用户不能占满全部连接
const MAX_PER_USER: usize = 8;
/// 同时执行的 `CheckConfig`（`mihomo -t`）上限
const MAX_CHECKS: usize = 2;
/// 授权之前的单帧上限：握手和查询状态的消息都很小
const UNAUTHORIZED_FRAME: usize = 64 << 10;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 未授权的连接从建立起最多保持多久，期间的请求不会延长它
const UNAUTHORIZED_LIFETIME: Duration = Duration::from_secs(30);

pub async fn serve(mut listener: Listener, supervisor: Supervisor, layout: Layout) {
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let check_limit = Arc::new(Semaphore::new(MAX_CHECKS));
    let per_user = PerUser::default();
    // drop 时取消所有连接任务
    let mut tasks = JoinSet::new();
    loop {
        let stream = match listener.accept().await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!("cannot accept a connection: {e}");
                // 例如文件描述符耗尽，稍后再试
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            tracing::warn!("too many connections, dropping a new one");
            continue;
        };
        let (supervisor, layout, per_user, check_limit) =
            (supervisor.clone(), layout.clone(), per_user.clone(), check_limit.clone());
        tasks.spawn(async move {
            let _permit = permit;
            match handle(stream, &supervisor, &layout, &per_user, &check_limit).await {
                Ok(()) | Err(IpcError::Closed) => {}
                Err(e) => tracing::debug!("connection ended: {e}"),
            }
        });
    }
}

/// 各用户当前的连接数
#[derive(Clone, Default)]
struct PerUser(Arc<Mutex<HashMap<UserId, usize>>>);

/// 占用一个连接名额，drop 时归还
struct UserSlot {
    counts: PerUser,
    user: UserId,
}

impl PerUser {
    fn acquire(&self, user: UserId) -> Result<UserSlot, IpcError> {
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counts.entry(user.clone()).or_default();
        if *count >= MAX_PER_USER {
            return Err(IpcError::Unexpected(format!("user {user} has too many connections")));
        }
        *count += 1;
        Ok(UserSlot { counts: self.clone(), user })
    }
}

impl Drop for UserSlot {
    fn drop(&mut self) {
        let mut counts = self.counts.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.user);
            }
        }
    }
}

async fn handle<S>(
    stream: S,
    supervisor: &Supervisor,
    layout: &Layout,
    per_user: &PerUser,
    check_limit: &Arc<Semaphore>,
) -> Result<(), IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin + Peer,
{
    let deadline = tokio::time::Instant::now() + UNAUTHORIZED_LIFETIME;
    let mut conn = Connection::new(stream);
    conn.set_max_frame(UNAUTHORIZED_FRAME);
    // Unix 上连接建立时就能确定调用方，握手之前就计入它的连接数；Windows 上要等读过数据
    let early = if cfg!(unix) { Some(per_user.acquire(conn.get_ref().user()?)?) } else { None };
    let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.recv::<Request>())
        .await
        .map_err(|_| IpcError::Unexpected("handshake timed out".into()))??;
    let Request::Hello { protocol, client_version } = hello else {
        return Err(IpcError::Unexpected("the first message must be Hello".into()));
    };
    conn.send(&Response::HelloAck { protocol: PROTOCOL_VERSION, service_version: crate::VERSION.into() }).await?;
    if protocol != PROTOCOL_VERSION {
        tracing::info!(protocol, client_version, "rejected a client with another protocol version");
        return Ok(());
    }
    // Windows 上要读过数据之后才能取得调用方身份
    let user = conn.get_ref().user().map_err(IpcError::Io)?;
    let _slot = match early {
        Some(slot) => slot,
        None => per_user.acquire(user.clone())?,
    };
    let authorized = match AllowedUsers::load(&layout.allowed_users()) {
        Ok(users) => users.contains(&user),
        Err(e) => {
            tracing::warn!("cannot read the allowed users: {e}");
            false
        }
    };
    tracing::debug!(%user, authorized, client_version, "client connected");
    if authorized {
        conn.set_max_frame(cm_service_ipc::MAX_FRAME);
    }

    loop {
        let request = if authorized {
            conn.recv::<Request>().await?
        } else {
            tokio::time::timeout_at(deadline, conn.recv::<Request>()).await.map_err(|_| IpcError::Closed)??
        };
        let response = match request {
            Request::GetStatus => Response::Status(status(&supervisor.snapshot(), &user, authorized)),
            _ if !authorized => Response::error(
                ErrorCode::Unauthorized,
                format!(
                    "user {user} is not allowed to use the service (an administrator can run `clash-maid-service allow-user {user}`)"
                ),
            ),
            Request::Hello { .. } => Response::error(ErrorCode::Internal, "the handshake was already done"),
            Request::StartCore { channel, bundle, force } => {
                reply(supervisor.start(user.clone(), channel, bundle, force).await)
            }
            Request::StageRuntime { bundle } => reply(supervisor.stage(user.clone(), bundle).await),
            Request::CheckConfig { channel, bundle } => {
                reply(check_config(layout, &user, channel, &bundle, check_limit).await)
            }
            Request::StopCore => reply(supervisor.stop(user.clone()).await),
            Request::GetCoreLogs { since_seq, max } => {
                let logs = supervisor.logs();
                // 只给日志所属的用户看：输出里有节点地址和访问记录
                if supervisor.snapshot().log_owner.as_ref() == Some(&user) {
                    let (lines, next_seq) = logs.since(since_seq, max);
                    Response::CoreLogs { lines, next_seq }
                } else {
                    Response::CoreLogs { lines: Vec::new(), next_seq: logs.next_seq() }
                }
            }
            Request::ListCores => match Manifest::load(layout) {
                Ok(manifest) => Response::Cores(manifest.list()),
                Err(e) => Response::error(ErrorCode::Internal, format!("cannot read the core manifest: {e}")),
            },
            Request::Watch => {
                let Some(lease) = supervisor.watch(user.clone()).await else {
                    return Err(IpcError::Closed);
                };
                conn.send(&Response::Ok).await?;
                return watch(conn, lease).await;
            }
        };
        conn.send(&response).await?;
    }
}

/// 推送事件，直到任一方断开
async fn watch<S: AsyncRead + AsyncWrite + Unpin>(mut conn: Connection<S>, mut lease: Lease) -> Result<(), IpcError> {
    loop {
        tokio::select! {
            event = lease.events.recv() => match event {
                Some(event) => conn.send(&event).await?,
                None => return Ok(()),
            },
            request = conn.recv::<Request>() => {
                request?;
                return Err(IpcError::Unexpected("requests are not accepted on a Watch connection".into()));
            }
        }
    }
}

fn reply(result: Result<Response, Failure>) -> Response {
    result.unwrap_or_else(|(code, message)| Response::Error { code, message })
}

async fn check_config(
    layout: &Layout,
    user: &UserId,
    channel: CoreChannel,
    bundle: &RuntimeBundle,
    limit: &Arc<Semaphore>,
) -> Result<Response, Failure> {
    let _permit = limit.acquire().await.map_err(|_| (ErrorCode::Internal, "the service is shutting down".into()))?;
    let manifest = Manifest::load(layout).map_err(|e| (ErrorCode::Internal, e.to_string()))?;
    let core = manifest.verify(layout, channel).map_err(|e| (ErrorCode::UntrustedCore, e))?;
    let (dir, config_path) = home::prepare_check(layout, user, bundle).map_err(|e| match e {
        home::WriteError::Invalid(e) => (ErrorCode::InvalidBundle, e.to_string()),
        home::WriteError::Io(e) => (ErrorCode::Internal, e.to_string()),
    })?;
    check::check(&core.path, dir.path(), &config_path).await.map_err(|e| match e {
        check::CheckError::Invalid(message) => (ErrorCode::ConfigInvalid, message),
        check::CheckError::Spawn(message) => (ErrorCode::SpawnFailed, message),
    })?;
    Ok(Response::Ok)
}

/// 只告诉调用方当前所有者是不是自己，不透露其他用户的身份
fn status(snapshot: &Snapshot, user: &UserId, authorized: bool) -> ServiceStatus {
    let owner = match &snapshot.owner {
        None => Owner::None,
        Some(owner) if owner == user => Owner::Caller,
        Some(_) => Owner::Other,
    };
    ServiceStatus {
        service_version: crate::VERSION.into(),
        protocol: PROTOCOL_VERSION,
        authorized,
        owner,
        core: snapshot.core.clone(),
    }
}

/// 取得连接另一端的用户
pub trait Peer {
    fn user(&self) -> io::Result<UserId>;
}

#[cfg(unix)]
pub use unix::Listener;
#[cfg(windows)]
pub use windows::Listener;

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};

    use super::*;
    use crate::fsutil;

    pub struct Listener {
        inner: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        pub fn bind(layout: &Layout) -> io::Result<Self> {
            fsutil::create_dir(&layout.run, 0o755)?;
            let path = Path::new(&layout.endpoint);
            // 上次没有正常退出时留下的 socket；还能连上说明另一个实例正在运行
            if let Ok(meta) = fs::symlink_metadata(path)
                && meta.file_type().is_socket()
            {
                if std::os::unix::net::UnixStream::connect(path).is_ok() {
                    return Err(io::Error::new(io::ErrorKind::AddrInUse, "another instance is running"));
                }
                fs::remove_file(path)?;
            }
            let inner = UnixListener::bind(path)?;
            // 谁都可以连接，授权看 SO_PEERCRED
            fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
            Ok(Self { inner, path: path.to_owned() })
        }

        pub async fn accept(&mut self) -> io::Result<UnixStream> {
            Ok(self.inner.accept().await?.0)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    impl Peer for UnixStream {
        fn user(&self) -> io::Result<UserId> {
            Ok(UserId::from_uid(self.peer_cred()?.uid()))
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::os::windows::io::AsRawHandle as _;
    use std::ptr::null_mut;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, RevertToSelf, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    use super::*;
    use crate::winsec::SecurityDescriptor;

    /// SYSTEM、Administrators 和管道的创建者完全控制；其他登录用户只能读写（0x12018b = FILE_GENERIC_READ |
    /// FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES），不能创建新的服务端实例
    const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12018b;;;AU)";

    pub struct Listener {
        name: String,
        security: SecurityDescriptor,
        next: NamedPipeServer,
    }

    impl Listener {
        pub fn bind(layout: &Layout) -> io::Result<Self> {
            let security = SecurityDescriptor::from_sddl(PIPE_SDDL)?;
            // 第一个实例：管道名已被别人占用时失败，而不是加入别人的管道
            let next = create(&layout.endpoint, &security, true)?;
            Ok(Self { name: layout.endpoint.clone(), security, next })
        }

        pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            let connected = self.next.connect().await;
            let next = create(&self.name, &self.security, false)?;
            let pipe = std::mem::replace(&mut self.next, next);
            connected.map(|()| pipe)
        }
    }

    fn create(name: &str, security: &SecurityDescriptor, first: bool) -> io::Result<NamedPipeServer> {
        let mut attributes = security.attributes();
        // SAFETY: attributes 和其中的安全描述符在调用期间有效
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
        }
    }

    impl Peer for NamedPipeServer {
        /// 模拟客户端取得线程令牌中的用户 SID。不用 `GetNamedPipeClientProcessId`：进程号可能被复用
        fn user(&self) -> io::Result<UserId> {
            // SAFETY: 模拟和恢复之间没有 await，始终在同一个线程上；恢复失败时不能带着客户端的身份继续运行
            unsafe {
                if ImpersonateNamedPipeClient(self.as_raw_handle()) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut token: HANDLE = null_mut();
                let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
                let open_error = io::Error::last_os_error();
                if RevertToSelf() == 0 {
                    std::process::abort();
                }
                if opened == 0 {
                    return Err(open_error);
                }
                let user = token_user(token);
                CloseHandle(token);
                user
            }
        }
    }

    /// SAFETY: token 是有 TOKEN_QUERY 权限的令牌句柄
    unsafe fn token_user(token: HANDLE) -> io::Result<UserId> {
        unsafe {
            let mut len = 0;
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len);
            // u64 保证 TOKEN_USER 的对齐
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
                return Err(io::Error::last_os_error());
            }
            let info = &*buf.as_ptr().cast::<TOKEN_USER>();
            let mut text = null_mut();
            if ConvertSidToStringSidW(info.User.Sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            UserId::parse(&sid).ok_or_else(|| io::Error::other(format!("unexpected SID {sid}")))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use cm_service_ipc::client::Client;
    use cm_service_ipc::{CoreChannel, Event, LogLine};
    use tokio::net::UnixStream;

    use super::*;
    use crate::logs::CoreLogs;
    use crate::testutil::{self, bundle};

    fn me() -> UserId {
        // SAFETY: 没有前置条件
        UserId::from_uid(unsafe { libc::geteuid() })
    }

    async fn call(client: &mut Client, request: Request) -> Response {
        client.call(&request).await.unwrap()
    }

    #[tokio::test]
    async fn serves_clients() {
        let dir = tempfile::tempdir().unwrap();
        let layout = testutil::layout_with_core(dir.path()).await;
        let _controller = testutil::controller(&layout, &me());
        let supervisor = Supervisor::new(layout.clone(), CoreLogs::default(), Duration::from_secs(60));
        let server = tokio::spawn(serve(Listener::bind(&layout).unwrap(), supervisor.clone(), layout.clone()));

        // 不在授权名单中时只能查询状态
        let mut client = Client::connect(&layout.endpoint, "test").await.unwrap();
        assert_eq!(client.service_version(), crate::VERSION);
        let Response::Status(status) = call(&mut client, Request::GetStatus).await else { panic!() };
        assert_eq!((status.authorized, status.owner, status.core), (false, Owner::None, None));
        let e = client.call(&Request::ListCores).await.unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::Unauthorized));

        crate::fsutil::create_dir(&layout.state, 0o700).unwrap();
        let mut users = AllowedUsers::default();
        users.allow(me());
        users.save(&layout.allowed_users()).unwrap();
        let mut client = Client::connect(&layout.endpoint, "test").await.unwrap();
        let Response::Cores(cores) = call(&mut client, Request::ListCores).await else { panic!() };
        assert_eq!((cores[0].channel, cores[0].version.as_str()), (CoreChannel::Stable, "v1.2.3"));
        // 内核未启动时也可以独立校验配置
        assert_eq!(
            call(&mut client, Request::CheckConfig { channel: CoreChannel::Stable, bundle: bundle("name: ok\n") })
                .await,
            Response::Ok
        );
        let e = client
            .call(&Request::CheckConfig { channel: CoreChannel::Stable, bundle: bundle("bad: 1\n") })
            .await
            .unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::ConfigInvalid));
        let start = Request::StartCore { channel: CoreChannel::Stable, bundle: bundle("name: me\n"), force: false };
        let Response::Started { pid, .. } = call(&mut client, start).await else { panic!() };
        let Response::Status(status) = call(&mut client, Request::GetStatus).await else { panic!() };
        assert_eq!((status.authorized, status.owner), (true, Owner::Caller));
        assert_eq!(status.core.map(|c| c.pid), Some(pid));

        let mut lines: Vec<LogLine> = Vec::new();
        for _ in 0..100 {
            let Response::CoreLogs { lines: batch, .. } =
                call(&mut client, Request::GetCoreLogs { since_seq: 0, max: 100 }).await
            else {
                panic!()
            };
            if !batch.is_empty() {
                lines = batch;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(lines[0].line, "running name: me");

        // Watch 连接只推送事件
        let mut watcher = Client::connect(&layout.endpoint, "test").await.unwrap().watch().await.unwrap();
        std::fs::write(layout.owner_home(&me()).join("crash"), "").unwrap();
        let event = watcher.next().await.unwrap();
        assert!(matches!(event, Event::CoreExited { code: Some(2), restarting: true, .. }), "{event:?}");

        // 协议版本不同：回复自己的版本后断开
        let mut raw = Connection::new(UnixStream::connect(&layout.endpoint).await.unwrap());
        raw.send(&Request::Hello { protocol: 999, client_version: "future".into() }).await.unwrap();
        let ack = Response::HelloAck { protocol: PROTOCOL_VERSION, service_version: crate::VERSION.into() };
        assert_eq!(raw.recv::<Response>().await.unwrap(), ack);
        assert!(matches!(raw.recv::<Response>().await, Err(IpcError::Closed)));
        // 第一条消息必须是 Hello
        let mut raw = Connection::new(UnixStream::connect(&layout.endpoint).await.unwrap());
        raw.send(&Request::GetStatus).await.unwrap();
        assert!(matches!(raw.recv::<Response>().await, Err(IpcError::Closed)));

        assert_eq!(call(&mut client, Request::StopCore).await, Response::Ok);
        assert_eq!(Listener::bind(&layout).err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        server.abort();
        let _ = server.await;
        assert!(!std::path::Path::new(&layout.endpoint).exists());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn limits_connections() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(dir.path());
        let supervisor = Supervisor::new(layout.clone(), CoreLogs::default(), Duration::from_secs(60));
        let server = tokio::spawn(serve(Listener::bind(&layout).unwrap(), supervisor.clone(), layout.clone()));

        // 未授权时不接受大的消息
        let mut client = Client::connect(&layout.endpoint, "test").await.unwrap();
        let big = bundle(&"#".repeat(UNAUTHORIZED_FRAME));
        let e = client.call(&Request::StartCore { channel: CoreChannel::Stable, bundle: big, force: false }).await;
        assert!(matches!(e, Err(IpcError::Closed | IpcError::Io(_))), "{e:?}");

        // 每个用户的连接数有上限，断开后归还
        let mut clients = Vec::new();
        for _ in 0..MAX_PER_USER {
            clients.push(Client::connect(&layout.endpoint, "test").await.unwrap());
        }
        assert!(Client::connect(&layout.endpoint, "test").await.is_err());
        clients.pop();
        tokio::time::timeout(Duration::from_secs(5), async {
            while Client::connect(&layout.endpoint, "test").await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        server.abort();
        let _ = server.await;
        supervisor.shutdown().await;
    }
}
