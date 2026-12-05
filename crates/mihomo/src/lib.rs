//! mihomo 控制器的 REST + WebSocket 客户端。
//!
//! 客户端默认通过 unix socket（Linux）或命名管道（Windows）访问内核，见 `docs/02-core.md` §7–§8。
//! 本 crate 不做任何缓存或聚合，那些在 `cm-core` 中完成。

mod client;
mod endpoint;
mod error;
pub mod model;
mod ws;

pub use client::{DEFAULT_TIMEOUT, DelayTest, MihomoClient};
pub use endpoint::Endpoint;
pub use error::{MihomoError, Result};
pub use model::{
    ClashConfigs, ConnMetadata, Connection, ConnectionsSnapshot, Delay, DelayHistory, LogLevel, LogMessage, Memory,
    Proxies, Proxy, ProxyKind, ProxyProvider, ProxyState, Rule, RuleExtra, RuleProvider, SubscriptionInfo, Traffic,
    TunInfo, TunnelMode, Version,
};
pub use ws::EventStream;
