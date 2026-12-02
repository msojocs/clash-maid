//! 主程序与特权服务 clash-gpui-service 之间的 IPC 协议（docs/03-service.md §6），两边共用同一份代码。
//!
//! `Hello` / `HelloAck` 的形状任何版本都不能改：版本不同的两端要靠它们发现协议不匹配。

pub mod bundle;
pub mod client;
mod codec;
mod proto;

pub use codec::{Connection, IpcError, MAX_FRAME};
pub use proto::*;
