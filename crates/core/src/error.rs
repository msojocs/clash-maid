//! 对外统一的错误类型（docs/01-overview.md §8）。

use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use cg_config::ConfigError;
use cg_mihomo::MihomoError;

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

/// 错误类别，决定 UI 上显示的文案（i18n key）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// 找不到可用的内核二进制
    CoreNotFound,
    /// 内核启动失败：配置无效、就绪超时、进程立即退出
    CoreStartFailed,
    /// 内核运行中意外退出
    CoreCrashed,
    /// 操作需要内核在运行
    CoreNotRunning,
    /// 内核升级失败：下载、解压、校验或替换
    CoreUpgrade,
    /// 运行时配置没有通过 `mihomo -t` 校验
    ConfigInvalid,
    /// 订阅文件无法读取或解析
    ProfileInvalid,
    ProfileNotFound,
    /// 不能删除当前订阅或全局增强项
    ProfileInUse,
    /// 订阅下载失败
    Download,
    /// geo 数据下载、校验或导入失败
    GeoData,
    /// 检查应用更新失败：下载或解析更新清单
    AppUpdate,
    /// 设置无法保存或校验失败
    Settings,
    /// 新的入站端口已被其他程序占用
    PortInUse,
    Io,
    /// 与内核控制器通信失败
    Controller,
    /// 系统代理设置无法读取或写入
    SystemProxy,
    /// PAC 脚本有语法错误或没有定义 FindProxyForURL
    PacInvalid,
    /// 全局快捷键无法注册，通常是被其他程序占用
    Hotkey,
    /// 经内核的网络请求失败，例如查询 IP 信息
    Network,
    /// 与特权服务通信失败，或服务拒绝了请求
    Service,
    /// 服务正在为另一个用户运行内核，或者被另一个用户接管
    ServiceBusy,
    /// 配置引用的文件无法交给服务：读不到、在数据目录以外，或者总体积超限
    ServiceBundle,
    Cancelled,
    Internal,
    Unsupported,
}

impl ErrorKind {
    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::CoreNotFound => "error.core.not_found",
            Self::CoreStartFailed => "error.core.start_failed",
            Self::CoreCrashed => "error.core.crashed",
            Self::CoreNotRunning => "error.core.not_running",
            Self::CoreUpgrade => "error.core.upgrade",
            Self::ConfigInvalid => "error.config.invalid",
            Self::ProfileInvalid => "error.profile.invalid",
            Self::ProfileNotFound => "error.profile.not_found",
            Self::ProfileInUse => "error.profile.in_use",
            Self::Download => "error.profile.download",
            Self::GeoData => "error.geo",
            Self::AppUpdate => "error.app_update",
            Self::Settings => "error.settings",
            Self::PortInUse => "error.port_in_use",
            Self::Io => "error.io",
            Self::Controller => "error.controller",
            Self::SystemProxy => "error.system_proxy",
            Self::PacInvalid => "error.pac_invalid",
            Self::Hotkey => "error.hotkey",
            Self::Network => "error.network",
            Self::Service => "error.service.failed",
            Self::ServiceBusy => "error.service.busy",
            Self::ServiceBundle => "error.service.bundle",
            Self::Cancelled => "error.cancelled",
            Self::Internal => "error.internal",
            Self::Unsupported => "error.unsupported",
        }
    }
}

/// `kind` 决定提示文案，`detail` 放进可展开的详情。可以 clone，方便放进状态快照。
#[derive(Clone)]
pub struct CoreError {
    pub kind: ErrorKind,
    pub detail: String,
    pub source: Option<Arc<dyn StdError + Send + Sync>>,
}

impl CoreError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into(), source: None }
    }

    pub fn with_source(
        kind: ErrorKind,
        detail: impl Into<String>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self { kind, detail: detail.into(), source: Some(Arc::new(source)) }
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, detail)
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "the operation was cancelled")
    }

    /// 在详情前面加一段上下文，例如 “updating profile Foo: …”
    pub fn context(mut self, context: impl fmt::Display) -> Self {
        self.detail = format!("{context}: {}", self.detail);
        self
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == ErrorKind::Cancelled
    }
}

impl fmt::Debug for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreError").field("kind", &self.kind).field("detail", &self.detail).finish()
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl StdError for CoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref().map(|e| e as &(dyn StdError + 'static))
    }
}

impl PartialEq for CoreError {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.detail == other.detail
    }
}

impl From<MihomoError> for CoreError {
    fn from(e: MihomoError) -> Self {
        let kind = if e.is_connect() { ErrorKind::CoreNotRunning } else { ErrorKind::Controller };
        Self::with_source(kind, e.to_string(), e)
    }
}

impl From<ConfigError> for CoreError {
    fn from(e: ConfigError) -> Self {
        let kind = match &e {
            ConfigError::Io { .. } => ErrorKind::Io,
            _ => ErrorKind::Settings,
        };
        Self::with_source(kind, e.to_string(), e)
    }
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        Self::with_source(ErrorKind::Io, e.to_string(), e)
    }
}

impl From<tokio::task::JoinError> for CoreError {
    fn from(e: tokio::task::JoinError) -> Self {
        if e.is_cancelled() {
            return Self::cancelled();
        }
        let detail = match e.try_into_panic() {
            Ok(payload) => match payload.downcast::<String>() {
                Ok(s) => format!("task panicked: {s}"),
                Err(payload) => match payload.downcast::<&'static str>() {
                    Ok(s) => format!("task panicked: {s}"),
                    Err(_) => "task panicked".to_owned(),
                },
            },
            Err(e) => e.to_string(),
        };
        Self::internal(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        let e = CoreError::from(MihomoError::Api { status: 400, message: "bad".into() });
        assert_eq!(e.kind, ErrorKind::Controller);
        let e = CoreError::from(MihomoError::Io(std::io::ErrorKind::ConnectionRefused.into()));
        assert_eq!(e.kind, ErrorKind::CoreNotRunning);
        let e = CoreError::from(ConfigError::Invalid("x".into())).context("saving");
        assert_eq!(e.kind, ErrorKind::Settings);
        assert!(e.detail.starts_with("saving: "));
        assert!(e.source().is_some());
    }

    #[tokio::test]
    async fn join_errors() {
        let e = CoreError::from(tokio::spawn(async { panic!("boom") }).await.unwrap_err());
        assert_eq!(e.kind, ErrorKind::Internal);
        assert!(e.detail.contains("boom"), "{}", e.detail);

        let handle = tokio::spawn(std::future::pending::<()>());
        handle.abort();
        assert!(CoreError::from(handle.await.unwrap_err()).is_cancelled());
    }
}
