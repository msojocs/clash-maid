//! 内核生命周期（docs/02-core.md）：定位、校验、启动、就绪探测、配置下发、崩溃恢复。

pub mod apply;
pub mod backoff;
pub mod bundle;
pub mod locator;
pub mod manager;
pub mod output;
pub mod process;
pub mod service;
pub mod service_admin;
pub mod upgrade;
pub mod validator;
