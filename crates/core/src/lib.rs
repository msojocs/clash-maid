//! 应用服务层（docs/01-overview.md §5）：内核生命周期、运行时配置、订阅、代理、实时流、系统代理、日志。
//!
//! 与 GPUI 无关。所有状态以 `watch` 快照发布，命令返回 [`CoreTask`]，可以在任何执行器中 `await`。

pub mod app;
pub mod controller;
pub mod core;
pub mod crash;
pub mod error;
pub mod events;
pub mod geo;
pub mod icons;
pub mod ipinfo;
pub mod logging;
pub mod profiles;
pub mod proxies;
pub mod runtime;
pub mod settings;
pub mod sites;
pub mod streams;
pub mod sysproxy;
pub mod task;
pub mod unlock;
pub mod updater;
mod zip;

pub use app::{AppCore, Bundled, ServiceOutcome, StartupReport};
pub use error::{CoreError, ErrorKind, Result};
pub use task::CoreTask;

/// reqwest 使用 `rustls-no-provider`（特性在整个依赖图中统一，cg-mihomo 的客户端也受影响），
/// 构造任何 HTTP 客户端之前都要先安装 ring 后端。可以重复调用。
pub fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // 宿主已经安装了别的后端时保留它
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
