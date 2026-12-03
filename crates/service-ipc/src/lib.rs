//! 主程序与特权服务 clash-master-service 之间的 IPC 协议（docs/03-service.md §6），两边共用同一份代码。
//!
//! `Hello` / `HelloAck` 的形状任何版本都不能改：版本不同的两端要靠它们发现协议不匹配。

pub mod bundle;
pub mod client;
mod codec;
mod proto;

pub use codec::{Connection, IpcError, MAX_FRAME, decode, encode};
pub use proto::*;

/// 服务程序的文件名。安装包里它与主程序在同一个目录
pub const PROGRAM: &str = if cfg!(windows) { "clash-master-service.exe" } else { "clash-master-service" };
