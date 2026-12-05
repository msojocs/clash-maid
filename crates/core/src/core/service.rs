//! 特权服务的客户端一侧（docs/03-service.md §6–7）：健康检查、经服务启停内核、租约与内核输出。

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cm_config::settings::CoreChannel;
use cm_mihomo::Endpoint;
use cm_service_ipc::client::{self, Client, Watcher};
use cm_service_ipc::{self as ipc, ControllerAddr, ErrorCode, IpcError, Request, Response, RuntimeBundle};
use tokio_util::task::AbortOnDropHandle;

use super::manager::{RunMode, ServiceHealth};
use super::output::CoreOutput;
use crate::error::{CoreError, ErrorKind, Result};

pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
/// StartCore / StageRuntime 包含 `mihomo -t`，启动还要等控制器
const START_TIMEOUT: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const LOG_POLL: Duration = Duration::from_millis(500);
const LOG_BATCH: u32 = 500;

/// 按 docs/02-core.md §2 的规则决定运行模式。`tun` 是设置里的 TUN 开关（用户的意图，不是生成结果）
pub fn decide_run_mode(health: &ServiceHealth, tun: bool, prefer_service: bool) -> RunMode {
    if *health == ServiceHealth::Ready && (tun || prefer_service) { RunMode::Service } else { RunMode::Sidecar }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceProbe {
    pub health: ServiceHealth,
    /// 握手时服务报告的版本
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub pid: u32,
    pub controller: Endpoint,
    pub version: String,
}

/// 每个请求单独建立连接；租约（[`watch`](Self::watch)）是一条长连接
#[derive(Clone, Debug)]
pub struct ServiceClient {
    endpoint: String,
    /// 只对正式入口有意义：状态目录存在说明装过服务，连不上就是没在运行
    state_dir: Option<PathBuf>,
}

impl ServiceClient {
    pub fn new(endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        let state_dir = (endpoint == client::DEFAULT_ENDPOINT).then(system_state_dir);
        Self { endpoint, state_dir }
    }

    /// 正式入口；开发时可以用 `CLASH_MAID_SERVICE_ENDPOINT` 指向普通权限运行的服务
    pub fn system() -> Self {
        Self::new(client::endpoint())
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    async fn connect(&self) -> Result<Client, IpcError> {
        match tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(&self.endpoint, CLIENT_VERSION)).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "the service did not answer the handshake").into()),
        }
    }

    pub async fn probe(&self) -> ServiceProbe {
        let status = tokio::time::timeout(HEALTH_TIMEOUT, async {
            let mut client = self.connect().await?;
            match client.call(&Request::GetStatus).await? {
                Response::Status(status) => Ok(status),
                other => Err(client::unexpected(other)),
            }
        })
        .await;
        let (health, version) = match status {
            Err(_) => (ServiceHealth::Unavailable("the service did not respond in time".into()), None),
            Ok(Ok(status)) if !status.authorized => (ServiceHealth::Unauthorized, Some(status.service_version)),
            Ok(Ok(status)) => (ServiceHealth::Ready, Some(status.service_version)),
            Ok(Err(IpcError::ProtocolMismatch { service_version, .. })) => (
                ServiceHealth::VersionMismatch { service: service_version.clone(), expected: CLIENT_VERSION.into() },
                Some(service_version),
            ),
            Ok(Err(IpcError::Io(e)))
                if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
            {
                if self.state_dir.as_ref().is_some_and(|dir| dir.exists()) {
                    (ServiceHealth::Unavailable("the service is installed but not running".into()), None)
                } else {
                    (ServiceHealth::NotInstalled, None)
                }
            }
            Ok(Err(e)) => (ServiceHealth::Unavailable(e.to_string()), None),
        };
        ServiceProbe { health, version }
    }

    async fn call(&self, request: Request, timeout: Duration) -> Result<Response> {
        let call = async {
            let mut client = self.connect().await?;
            client.call(&request).await
        };
        match tokio::time::timeout(timeout, call).await {
            Ok(result) => result.map_err(service_error),
            Err(_) => Err(CoreError::new(ErrorKind::Service, "the system service did not respond in time")),
        }
    }

    /// 返回时控制器已经可以连接。`force` 停掉另一个用户正在运行的内核
    pub async fn start(&self, channel: CoreChannel, bundle: RuntimeBundle, force: bool) -> Result<Started> {
        let channel = match channel {
            CoreChannel::Stable => ipc::CoreChannel::Stable,
            CoreChannel::Alpha => ipc::CoreChannel::Alpha,
        };
        match self.call(Request::StartCore { channel, bundle, force }, START_TIMEOUT).await? {
            Response::Started { pid, controller, core_version } => {
                Ok(Started { pid, controller: controller_endpoint(controller)?, version: core_version })
            }
            other => Err(service_error(client::unexpected(other))),
        }
    }

    /// 服务登记的可信内核的通道和版本
    pub async fn cores(&self) -> Result<Vec<(CoreChannel, String)>> {
        match self.call(Request::ListCores, CALL_TIMEOUT).await? {
            Response::Cores(cores) => Ok(cores
                .into_iter()
                .map(|core| {
                    let channel = match core.channel {
                        ipc::CoreChannel::Stable => CoreChannel::Stable,
                        ipc::CoreChannel::Alpha => CoreChannel::Alpha,
                    };
                    (channel, core.version)
                })
                .collect()),
            other => Err(service_error(client::unexpected(other))),
        }
    }

    /// 校验并写入新配置，返回服务侧的配置路径，之后由控制器 `PUT /configs` 加载
    pub async fn stage(&self, bundle: RuntimeBundle) -> Result<String> {
        match self.call(Request::StageRuntime { bundle }, START_TIMEOUT).await? {
            Response::Staged { config_path } => Ok(config_path),
            other => Err(service_error(client::unexpected(other))),
        }
    }

    /// 让服务用可信内核在独立临时目录里校验配置，不改动运行中的内核和正式配置
    pub async fn check_config(&self, channel: CoreChannel, bundle: RuntimeBundle) -> Result<()> {
        let channel = match channel {
            CoreChannel::Stable => ipc::CoreChannel::Stable,
            CoreChannel::Alpha => ipc::CoreChannel::Alpha,
        };
        match self.call(Request::CheckConfig { channel, bundle }, START_TIMEOUT).await? {
            Response::Ok => Ok(()),
            other => Err(service_error(client::unexpected(other))),
        }
    }

    /// 内核已经不在运行也算成功
    pub async fn stop(&self) -> Result<()> {
        match self.call(Request::StopCore, CALL_TIMEOUT).await {
            Ok(_) => Ok(()),
            Err(e) if e.kind == ErrorKind::CoreNotRunning => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// 租约：连接断开 30 秒后服务停止内核
    pub async fn watch(&self) -> Result<Watcher> {
        let watch = async { self.connect().await?.watch().await };
        match tokio::time::timeout(CALL_TIMEOUT, watch).await {
            Ok(result) => result.map_err(service_error),
            Err(_) => Err(CoreError::new(ErrorKind::Service, "the system service did not respond in time")),
        }
    }

    /// 服务日志的当前序号，之后的输出属于下一次启动
    pub async fn log_seq(&self) -> Result<u64> {
        match self.call(Request::GetCoreLogs { since_seq: u64::MAX, max: 0 }, CALL_TIMEOUT).await? {
            Response::CoreLogs { next_seq, .. } => Ok(next_seq),
            other => Err(service_error(client::unexpected(other))),
        }
    }

    /// 把服务侧的内核输出持续转到 `output`，直到返回的句柄被 drop
    pub fn pump_logs(&self, since: u64, output: Arc<CoreOutput>) -> AbortOnDropHandle<()> {
        let service = self.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            let mut since = since;
            let mut conn = None;
            loop {
                if conn.is_none() {
                    conn = service.connect().await.ok();
                }
                let mut full = false;
                if let Some(client) = &mut conn {
                    match client.call(&Request::GetCoreLogs { since_seq: since, max: LOG_BATCH }).await {
                        Ok(Response::CoreLogs { lines, next_seq }) => {
                            full = lines.len() == LOG_BATCH as usize;
                            for line in lines {
                                output.push(line.line);
                            }
                            since = next_seq;
                        }
                        _ => conn = None,
                    }
                }
                if !full {
                    tokio::time::sleep(LOG_POLL).await;
                }
            }
        }))
    }
}

fn controller_endpoint(addr: ControllerAddr) -> Result<Endpoint> {
    match addr {
        #[cfg(unix)]
        ControllerAddr::Unix(path) => Ok(Endpoint::Unix(path.into())),
        #[cfg(windows)]
        ControllerAddr::Pipe(name) => Ok(Endpoint::Pipe(name)),
        other => Err(CoreError::new(ErrorKind::Service, format!("unsupported controller address {other:?}"))),
    }
}

fn service_error(e: IpcError) -> CoreError {
    let kind = match e.code() {
        Some(ErrorCode::OwnerBusy) => ErrorKind::ServiceBusy,
        Some(ErrorCode::ConfigInvalid) => ErrorKind::ConfigInvalid,
        Some(ErrorCode::InvalidBundle) => ErrorKind::ServiceBundle,
        // 服务里没有这个通道的可信内核，或者内核文件与登记的不一致
        Some(ErrorCode::UntrustedCore) => ErrorKind::CoreNotFound,
        Some(ErrorCode::SpawnFailed) => ErrorKind::CoreStartFailed,
        Some(ErrorCode::NotRunning) => ErrorKind::CoreNotRunning,
        _ => ErrorKind::Service,
    };
    let detail = match &e {
        IpcError::Service { message, .. } => format!("system service: {message}"),
        e => format!("system service: {e}"),
    };
    CoreError::with_source(kind, detail, e)
}

#[cfg(unix)]
fn system_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/clash-maid-service")
}

#[cfg(windows)]
fn system_state_dir() -> PathBuf {
    let data = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    data.join("clash-maid-service")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_mode_follows_the_table() {
        let ready = ServiceHealth::Ready;
        assert_eq!(decide_run_mode(&ready, false, true), RunMode::Service);
        assert_eq!(decide_run_mode(&ready, true, false), RunMode::Service);
        assert_eq!(decide_run_mode(&ready, false, false), RunMode::Sidecar);
        for health in [
            ServiceHealth::Unknown,
            ServiceHealth::NotInstalled,
            ServiceHealth::Unauthorized,
            ServiceHealth::Unavailable("x".into()),
            ServiceHealth::VersionMismatch { service: "0.0.1".into(), expected: "0.1.0".into() },
        ] {
            assert_eq!(decide_run_mode(&health, true, true), RunMode::Sidecar, "{health:?}");
        }
    }

    #[tokio::test]
    async fn missing_service_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("service.sock").to_string_lossy().into_owned();
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\clash-maid-test-{}", std::process::id());
        let probe = ServiceClient::new(endpoint).probe().await;
        assert_eq!(probe, ServiceProbe { health: ServiceHealth::NotInstalled, version: None });
        drop(dir);
    }

    #[test]
    fn errors_keep_their_meaning() {
        let e = service_error(IpcError::Service { code: ErrorCode::OwnerBusy, message: "busy".into() });
        assert_eq!((e.kind, e.detail.as_str()), (ErrorKind::ServiceBusy, "system service: busy"));
        let e = service_error(IpcError::Service { code: ErrorCode::ConfigInvalid, message: "bad".into() });
        assert_eq!(e.kind, ErrorKind::ConfigInvalid);
        assert_eq!(service_error(IpcError::Closed).kind, ErrorKind::Service);
    }
}
