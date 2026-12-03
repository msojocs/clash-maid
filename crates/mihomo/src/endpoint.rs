use std::fmt;
#[cfg(unix)]
use std::path::PathBuf;

use url::Url;

/// 内核控制器地址。本地 socket / 命名管道上 mihomo 不校验 secret，访问控制靠文件系统权限或管道 ACL。
#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    /// 完整管道名，例如 `\\.\pipe\clash-master-mihomo-1a2b3c4d`
    #[cfg(windows)]
    Pipe(String),
    /// 仅供调试或连接远程内核
    Tcp { base: Url, secret: Option<String> },
}

impl Endpoint {
    /// 生成 HTTP 请求的基地址。本地通道统一用 `http://localhost/`，实际传输由 reqwest 的连接器决定。
    pub(crate) fn http_base(&self) -> Url {
        match self {
            Self::Tcp { base, .. } => base.clone(),
            #[allow(unreachable_patterns)]
            _ => Url::parse("http://localhost/").expect("static url"),
        }
    }

    pub(crate) fn secret(&self) -> Option<&str> {
        match self {
            Self::Tcp { secret, .. } => secret.as_deref().filter(|s| !s.is_empty()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }
}

// secret 不能进日志
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => f.debug_tuple("Unix").field(path).finish(),
            #[cfg(windows)]
            Self::Pipe(name) => f.debug_tuple("Pipe").field(name).finish(),
            Self::Tcp { base, secret } => f
                .debug_struct("Tcp")
                .field("base", &base.as_str())
                .field("secret", &secret.as_ref().map(|_| "***"))
                .finish(),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
            #[cfg(windows)]
            Self::Pipe(name) => write!(f, "pipe:{name}"),
            Self::Tcp { base, .. } => write!(f, "{base}"),
        }
    }
}
