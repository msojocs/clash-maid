//! 与操作系统打交道的功能（docs/07-platform.md），支持 Windows、Linux 和 macOS。

pub mod autostart;
#[cfg(unix)]
mod cmd;
#[cfg(target_os = "linux")]
mod desktop;
pub mod elevation;
pub mod icon;
#[cfg(windows)]
pub mod identity;
pub mod install;
pub mod ipc;
pub mod net;
pub mod os;
pub mod process;
#[cfg(windows)]
mod reg;
pub mod scheme;
pub mod single_instance;
pub mod sysproxy;
#[cfg(windows)]
mod win;

/// 应用标识：Windows 的 AUMID 和注册表值名，Linux 的 `.desktop` 文件名、Wayland `app_id` 和托盘 id
pub const APP_ID: &str = "io.github.msojocs.clash_maid";
/// 显示给用户的名称
pub const APP_NAME: &str = "Clash Maid";
