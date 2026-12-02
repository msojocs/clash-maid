//! 主程序一侧的客户端：连接、握手、请求、租约（docs/03-service.md §6）

use std::io;

use crate::codec::{Connection, IpcError};
use crate::proto::{Event, PROTOCOL_VERSION, Request, Response};

/// 服务的 IPC 入口；开发时可以用 `CLASH_GPUI_SERVICE_ENDPOINT` 指向一个普通权限运行的服务
#[cfg(unix)]
pub const DEFAULT_ENDPOINT: &str = "/run/clash-gpui-service/service.sock";
#[cfg(windows)]
pub const DEFAULT_ENDPOINT: &str = r"\\.\pipe\clash-gpui-service";
pub const ENDPOINT_ENV: &str = "CLASH_GPUI_SERVICE_ENDPOINT";

pub fn endpoint() -> String {
    std::env::var(ENDPOINT_ENV).ok().filter(|e| !e.is_empty()).unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned())
}

#[cfg(unix)]
pub type Stream = tokio::net::UnixStream;
#[cfg(windows)]
pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

pub struct Client {
    conn: Connection<Stream>,
    service_version: String,
}

impl Client {
    /// 连接并握手。服务没装或没在运行时是 `Io`（NotFound / ConnectionRefused）
    pub async fn connect(endpoint: &str, client_version: &str) -> Result<Self, IpcError> {
        let mut conn = Connection::new(open(endpoint).await?);
        conn.send(&Request::Hello { protocol: PROTOCOL_VERSION, client_version: client_version.to_owned() }).await?;
        match conn.recv().await? {
            Response::HelloAck { protocol, service_version } if protocol == PROTOCOL_VERSION => {
                Ok(Self { conn, service_version })
            }
            Response::HelloAck { protocol, service_version } => {
                Err(IpcError::ProtocolMismatch { protocol, service_version })
            }
            other => Err(unexpected(other)),
        }
    }

    pub fn service_version(&self) -> &str {
        &self.service_version
    }

    /// 服务回复的 `Error` 转成 `IpcError::Service`
    pub async fn call(&mut self, request: &Request) -> Result<Response, IpcError> {
        self.conn.send(request).await?;
        match self.conn.recv().await? {
            Response::Error { code, message } => Err(IpcError::Service { code, message }),
            response => Ok(response),
        }
    }

    /// 转成租约连接，之后只收事件；连接断开 30 秒后服务停止内核
    pub async fn watch(mut self) -> Result<Watcher, IpcError> {
        match self.call(&Request::Watch).await? {
            Response::Ok => Ok(Watcher { conn: self.conn }),
            other => Err(unexpected(other)),
        }
    }
}

pub struct Watcher {
    conn: Connection<Stream>,
}

impl Watcher {
    pub async fn next(&mut self) -> Result<Event, IpcError> {
        self.conn.recv().await
    }
}

pub fn unexpected(response: Response) -> IpcError {
    IpcError::Unexpected(format!("{response:?}").chars().take(200).collect())
}

#[cfg(unix)]
async fn open(endpoint: &str) -> io::Result<Stream> {
    Stream::connect(endpoint).await
}

#[cfg(windows)]
async fn open(endpoint: &str) -> io::Result<Stream> {
    use std::time::{Duration, Instant};

    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_secs(1);
    let pipe = loop {
        match ClientOptions::new().open(endpoint) {
            Ok(pipe) => break pipe,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    };
    verify_server(&pipe)?;
    Ok(pipe)
}

/// 普通用户也能抢先创建同名管道，冒充服务收走配置（里面有节点密码）。服务以 LocalSystem 运行，
/// 它创建的管道属于 SYSTEM 或 Administrators，普通用户无法把对象的所有者设成这两者
#[cfg(windows)]
fn verify_server(pipe: &Stream) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };

    if std::env::var_os(ENDPOINT_ENV).is_some() {
        // 开发时服务以普通用户身份运行
        return Ok(());
    }
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: 句柄在 pipe 的生命周期内有效；descriptor 由系统分配，用完以 LocalFree 释放，owner 指向它内部
    let trusted = unsafe {
        let err = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let trusted =
            IsWellKnownSid(owner, WinLocalSystemSid) != 0 || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0;
        LocalFree(descriptor);
        trusted
    };
    if trusted {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "the service pipe is not owned by SYSTEM"))
    }
}
