//! 设置模型、持久化、迁移，以及生成内核运行配置的增强管线（docs/04-config.md）。
//!
//! 这个 crate 不依赖 cm-mihomo / cm-core，除 tokio 外不含平台相关代码。

mod error;

pub mod base;
pub mod cvr;
pub mod dns;
pub mod effects;
pub mod enhance;
pub mod fs;
pub mod names;
pub mod paths;
pub mod profile;
pub mod redact;
pub mod rule;
pub mod settings;
pub mod share_uri;
pub mod state;
pub mod store;
pub mod subscription;
pub mod yaml;

pub use base::ClashBase;
pub use dns::DnsConfig;
pub use effects::Effects;
pub use enhance::{EnhanceInput, EnhanceOutput, enhance};
pub use error::{ConfigError, Result};
pub use names::ConfigNames;
pub use paths::AppPaths;
pub use profile::{ProfileItem, ProfileKind, ProfileOption, Profiles, Uid};
pub use settings::AppSettings;
pub use state::AppState;
pub use store::{Change, ConfigStore, LoadReport, LoadSource, Migration, Persist};
