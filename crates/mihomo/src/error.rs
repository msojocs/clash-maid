use tokio_tungstenite::tungstenite;

pub type Result<T, E = MihomoError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum MihomoError {
    /// 连接、读写或超时等传输层错误
    #[error("request to mihomo failed: {0}")]
    Http(#[from] reqwest::Error),
    /// mihomo 返回了非 2xx 状态码；`message` 取自响应体的 `{"message": ...}`
    #[error("mihomo returned {status}: {message}")]
    Api { status: u16, message: String },
    #[error("invalid response from mihomo: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("websocket error: {0}")]
    WebSocket(Box<tungstenite::Error>),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

impl From<tungstenite::Error> for MihomoError {
    fn from(e: tungstenite::Error) -> Self {
        Self::WebSocket(Box::new(e))
    }
}

impl MihomoError {
    /// 内核不可达（socket 不存在、拒绝连接、管道不存在）。CoreManager 据此判断内核是否还活着。
    pub fn is_connect(&self) -> bool {
        match self {
            Self::Http(e) => e.is_connect(),
            Self::Io(e) => matches!(
                e.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
            ),
            Self::WebSocket(e) => matches!(**e, tungstenite::Error::Io(_)),
            _ => false,
        }
    }

    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Http(e) => e.is_timeout(),
            Self::Api { status, .. } => *status == 504,
            Self::Io(e) => e.kind() == std::io::ErrorKind::TimedOut,
            _ => false,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            Self::Http(e) => e.status().map(|s| s.as_u16()),
            _ => None,
        }
    }
}
