//! 消息类型（docs/03-service.md §6.2）

use serde::{Deserialize, Serialize};

/// 不兼容的改动才加一
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CoreChannel {
    Stable,
    Alpha,
}

impl CoreChannel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Alpha];

    /// 可信内核目录中的文件名（不带扩展名）
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "maid-mihomo",
            Self::Alpha => "maid-mihomo-alpha",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Hello {
        protocol: u32,
        client_version: String,
    },
    GetStatus,
    StartCore {
        channel: CoreChannel,
        bundle: RuntimeBundle,
        /// 另一个用户的内核在运行时停掉它
        force: bool,
    },
    /// 为热重载写入新配置；返回服务侧的 config 路径，客户端再通过控制器 PUT /configs
    StageRuntime {
        bundle: RuntimeBundle,
    },
    /// 校验配置但不改动运行中的内核与正式配置（编辑器“保存前校验”、内核未运行时的预校验）
    CheckConfig {
        channel: CoreChannel,
        bundle: RuntimeBundle,
    },
    StopCore,
    GetCoreLogs {
        since_seq: u64,
        max: u32,
    },
    ListCores,
    /// 长连接：回复 `Ok` 后服务持续推送 `Event`，连接即“租约”
    Watch,
}

/// 内核运行需要的全部内容；客户端不能让服务读取任何路径
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeBundle {
    #[serde(with = "serde_bytes")]
    pub config_yaml: Vec<u8>,
    pub files: Vec<BundleFile>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BundleFile {
    /// 相对于工作目录，用 `/` 分隔
    pub path: String,
    #[serde(with = "serde_bytes")]
    pub content: Vec<u8>,
    /// 只在文件不存在时写入，例如 http provider 的缓存：内核运行中下载的更新不被旧内容覆盖
    pub seed: bool,
}

impl RuntimeBundle {
    pub fn size(&self) -> u64 {
        let files: u64 = self.files.iter().map(|f| f.content.len() as u64).sum();
        self.config_yaml.len() as u64 + files
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Response {
    HelloAck { protocol: u32, service_version: String },
    Status(ServiceStatus),
    Started { pid: u32, controller: ControllerAddr, core_version: String },
    Staged { config_path: String },
    Ok,
    CoreLogs { lines: Vec<LogLine>, next_seq: u64 },
    Cores(Vec<CoreInfo>),
    Error { code: ErrorCode, message: String },
}

impl Response {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error { code, message: message.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// 内核意外退出；`restarting` 为 false 表示服务放弃了重启
    CoreExited {
        code: Option<i32>,
        last_lines: Vec<String>,
        restarting: bool,
    },
    CoreRestarted {
        pid: u32,
    },
    /// 另一个用户接管了服务，本连接的内核已经停止
    TakenOver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    ProtocolMismatch,
    Unauthorized,
    OwnerBusy,
    UntrustedCore,
    InvalidBundle,
    ConfigInvalid,
    SpawnFailed,
    NotRunning,
    Internal,
}

/// 内核控制器地址：Linux 为 unix socket 路径，Windows 为管道名
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControllerAddr {
    Unix(String),
    Pipe(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub service_version: String,
    pub protocol: u32,
    /// 调用方是否在授权名单中（`GetStatus` 不要求授权，供排障使用）
    pub authorized: bool,
    /// 当前所有者是否是调用方本人；其他用户的身份不透露
    pub owner: Owner,
    pub core: Option<RunningCore>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    None,
    Caller,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunningCore {
    pub pid: u32,
    pub channel: CoreChannel,
    pub version: String,
    /// 秒级时间戳
    pub since: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoreInfo {
    pub channel: CoreChannel,
    pub version: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub seq: u64,
    pub line: String,
}
