//! URL scheme 的登记（docs/07-platform.md §6.3）。
//!
//! `clash-maid://` 总是登记；`clash://` 只在没有其他程序登记时才登记，不和别的客户端抢。

use std::io;
use std::path::Path;

/// 本应用专属的 scheme
pub const OWN_SCHEME: &str = "clash-maid";
/// 各客户端通用的 scheme
pub const SHARED_SCHEME: &str = "clash";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemeOwner {
    Nobody,
    Us,
    /// 其他程序：Windows 上是打开命令，Linux 上是 `.desktop` 文件名
    Other(String),
}

/// 启动时调用：专属 scheme 总是指向当前程序；通用 scheme 没有主人时才登记
pub fn ensure_registered(launcher: &Path) -> io::Result<()> {
    if owner(OWN_SCHEME, launcher)? != SchemeOwner::Us {
        register(OWN_SCHEME, launcher)?;
    }
    if owner(SHARED_SCHEME, launcher)? == SchemeOwner::Nobody {
        register(SHARED_SCHEME, launcher)?;
    }
    Ok(())
}

#[cfg(windows)]
pub use self::windows::{owner, register, unregister};

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::APP_NAME;
    use crate::reg::{self, Key};

    fn class_key(scheme: &str) -> String {
        format!(r"Software\Classes\{scheme}")
    }

    fn command(launcher: &Path) -> String {
        format!("\"{}\" \"%1\"", launcher.display())
    }

    /// 看 HKCR，也就是 HKCU 和 HKLM 合并后的结果，与系统实际使用的一致
    pub fn owner(scheme: &str, launcher: &Path) -> io::Result<SchemeOwner> {
        let registered = match Key::open_classes(&format!(r"{scheme}\shell\open\command"))? {
            Some(key) => key.get_string("")?,
            None => None,
        };
        Ok(match registered {
            None => SchemeOwner::Nobody,
            Some(cmd) if cmd.eq_ignore_ascii_case(&command(launcher)) => SchemeOwner::Us,
            Some(cmd) => SchemeOwner::Other(cmd),
        })
    }

    pub fn register(scheme: &str, launcher: &Path) -> io::Result<()> {
        let root = class_key(scheme);
        let key = Key::create(&root)?;
        key.set_string("", &format!("URL:{APP_NAME}"))?;
        key.set_string("URL Protocol", "")?;
        Key::create(&format!(r"{root}\DefaultIcon"))?.set_string("", &format!("\"{}\",0", launcher.display()))?;
        Key::create(&format!(r"{root}\shell\open\command"))?.set_string("", &command(launcher))
    }

    /// 只删除指向本程序的登记
    pub fn unregister(scheme: &str, launcher: &Path) -> io::Result<()> {
        let ours = match Key::open(&format!(r"{}\shell\open\command", class_key(scheme)), false)? {
            Some(key) => key.get_string("")?.is_some_and(|cmd| cmd.eq_ignore_ascii_case(&command(launcher))),
            None => false,
        };
        if ours { reg::delete_tree(&class_key(scheme)) } else { Ok(()) }
    }
}

#[cfg(target_os = "linux")]
pub use self::linux::{Integration, desktop_entry, integrate, integration, owner, register, remove_integration};

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::{APP_ID, APP_NAME, cmd, desktop, icon};

    /// 用户目录里本应用的桌面文件
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Integration {
        None,
        Current,
        /// 指向别的位置，比如 AppImage 被移动了
        Stale,
    }

    fn mime(scheme: &str) -> String {
        format!("x-scheme-handler/{scheme}")
    }

    fn entry_name() -> String {
        format!("{APP_ID}.desktop")
    }

    fn icon_path(data: &Path) -> PathBuf {
        data.join("icons/hicolor/256x256/apps").join(format!("{APP_ID}.png"))
    }

    fn user_data_dir() -> io::Result<PathBuf> {
        dirs::data_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cannot determine the data directory"))
    }

    pub fn owner(scheme: &str, _launcher: &Path) -> io::Result<SchemeOwner> {
        let handler = cmd::run("xdg-mime", &["query", "default", &mime(scheme)])?;
        Ok(match handler.trim() {
            "" => SchemeOwner::Nobody,
            name if name == entry_name() => SchemeOwner::Us,
            name => SchemeOwner::Other(name.to_string()),
        })
    }

    /// 需要先有桌面文件：软件包自带，AppImage 和 tar 包由 [`integrate`] 写入
    pub fn register(scheme: &str, _launcher: &Path) -> io::Result<()> {
        if desktop_entry().is_none() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} is not installed", entry_name())));
        }
        cmd::run("xdg-mime", &["default", &entry_name(), &mime(scheme)]).map(drop)
    }

    /// 已安装的桌面文件：用户目录优先，然后是 `$XDG_DATA_DIRS`
    pub fn desktop_entry() -> Option<PathBuf> {
        user_data_dir()
            .into_iter()
            .chain(desktop::system_data_dirs())
            .map(|dir| dir.join("applications").join(entry_name()))
            .find(|path| path.is_file())
    }

    pub fn integration(launcher: &Path) -> Integration {
        let Ok(data) = user_data_dir() else { return Integration::None };
        match fs::read_to_string(data.join("applications").join(entry_name())) {
            Ok(text) if text == entry_text(launcher) => Integration::Current,
            Ok(_) => Integration::Stale,
            Err(_) => Integration::None,
        }
    }

    /// “集成到桌面”（AppImage、tar 包）：把桌面文件和图标写到用户目录
    pub fn integrate(launcher: &Path) -> io::Result<()> {
        let data = user_data_dir()?;
        let icon_path = icon_path(&data);
        if let Some(dir) = icon_path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&icon_path, icon::png(icon::APP_COLOR, 256))?;
        let applications = data.join("applications");
        desktop::write_file(&applications.join(entry_name()), &entry_text(launcher))?;
        update_database(&applications);
        Ok(())
    }

    pub fn remove_integration() -> io::Result<()> {
        let data = user_data_dir()?;
        for path in [data.join("applications").join(entry_name()), icon_path(&data)] {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        update_database(&data.join("applications"));
        Ok(())
    }

    /// 只是刷新缓存，失败了 xdg-mime 也能找到文件
    fn update_database(applications: &Path) {
        if let Err(e) = cmd::run("update-desktop-database", &[applications]) {
            tracing::debug!("cannot update the desktop database: {e}");
        }
    }

    /// `StartupWMClass` 必须与窗口的 app_id 一致，任务栏才能把窗口和图标对应起来
    pub(super) fn entry_text(launcher: &Path) -> String {
        let exec = format!("{} %u", desktop::exec_arg(&launcher.to_string_lossy()));
        let mime_types = format!("{};{};", mime(OWN_SCHEME), mime(SHARED_SCHEME));
        desktop::render(&[
            ("Type", "Application"),
            ("Name", APP_NAME),
            ("Exec", &exec),
            ("Icon", APP_ID),
            ("Categories", "Network;"),
            ("Terminal", "false"),
            ("StartupWMClass", APP_ID),
            ("MimeType", &mime_types),
        ])
    }
}

#[cfg(target_os = "macos")]
pub use self::macos::{owner, register};

/// macOS 的 URL scheme 在 `.app/Contents/Info.plist` 的 `CFBundleURLTypes` 中声明，由 LaunchServices 自动登记
#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    pub fn owner(_scheme: &str, _launcher: &Path) -> io::Result<SchemeOwner> {
        Ok(SchemeOwner::Us)
    }

    pub fn register(_scheme: &str, _launcher: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_text() {
        let text = linux::entry_text(Path::new("/home/u/clash-maid.AppImage"));
        assert!(text.starts_with("[Desktop Entry]\nType=Application\n"), "{text}");
        assert!(text.contains("\nExec=/home/u/clash-maid.AppImage %u\n"), "{text}");
        assert!(text.contains("\nMimeType=x-scheme-handler/clash-maid;x-scheme-handler/clash;\n"), "{text}");
        assert!(text.contains(&format!("\nStartupWMClass={}\n", crate::APP_ID)), "{text}");
    }
}
