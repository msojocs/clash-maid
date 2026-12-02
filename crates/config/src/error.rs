use std::io;
use std::path::PathBuf;

pub type Result<T, E = ConfigError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// 文件能读出来，但内容不是合法的 YAML 或者结构不对
    #[error("{}: {message}", path.display())]
    Parse { path: PathBuf, message: String },
    #[error("invalid yaml: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    /// `Persist::validate` 拒绝了修改后的值
    #[error("invalid value: {0}")]
    Invalid(String),
    #[error("migration from v{from} failed: {message}")]
    Migration { from: u32, message: String },
    #[error("background task failed: {0}")]
    Task(String),
}

impl ConfigError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}
