//! 开机自启（docs/07-platform.md §5）。
//!
//! Windows 写 `HKCU\…\Run`，Linux 写 `$XDG_CONFIG_HOME/autostart/<APP_ID>.desktop`，都带 `--silent`。

use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutostartStatus {
    Off,
    /// 已登记。`current` 为 false 表示登记的不是当前程序（便携版移动了目录，或者更新后路径变了）
    On {
        current: bool,
    },
    /// 用户在任务管理器（Windows）或桌面环境的设置中禁用了，不强行改回
    DisabledBySystem,
}

/// 启动时和设置变化时调用：开启时补上或修正登记，关闭时删除。返回之后的状态。
pub fn sync(enabled: bool, launcher: &Path) -> io::Result<AutostartStatus> {
    if !enabled {
        disable()?;
        return Ok(AutostartStatus::Off);
    }
    match status(launcher)? {
        AutostartStatus::Off | AutostartStatus::On { current: false } => {
            enable(launcher)?;
            Ok(AutostartStatus::On { current: true })
        }
        status => Ok(status),
    }
}

#[cfg(windows)]
pub use self::windows::{disable, enable, status};

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::APP_ID;
    use crate::reg::Key;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// 任务管理器“启动”页的开关
    const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    fn command(launcher: &Path) -> String {
        format!("\"{}\" --silent", launcher.display())
    }

    pub fn status(launcher: &Path) -> io::Result<AutostartStatus> {
        let registered = match Key::open(RUN_KEY, false)? {
            Some(key) => key.get_string(APP_ID)?,
            None => None,
        };
        let Some(registered) = registered else { return Ok(AutostartStatus::Off) };
        if disabled_by_system()? {
            return Ok(AutostartStatus::DisabledBySystem);
        }
        Ok(AutostartStatus::On { current: registered.eq_ignore_ascii_case(&command(launcher)) })
    }

    /// 第一个字节是奇数表示禁用
    fn disabled_by_system() -> io::Result<bool> {
        let Some(key) = Key::open(APPROVED_KEY, false)? else { return Ok(false) };
        Ok(key.get_binary(APP_ID)?.and_then(|data| data.first().copied()).is_some_and(|flag| flag & 1 == 1))
    }

    pub fn enable(launcher: &Path) -> io::Result<()> {
        Key::create(RUN_KEY)?.set_string(APP_ID, &command(launcher))
    }

    pub fn disable() -> io::Result<()> {
        match Key::open(RUN_KEY, true)? {
            Some(key) => key.delete_value(APP_ID),
            None => Ok(()),
        }
    }
}

#[cfg(unix)]
pub use self::linux::{disable, enable, status};

#[cfg(unix)]
mod linux {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::desktop;
    use crate::{APP_ID, APP_NAME};

    fn entry_path() -> io::Result<PathBuf> {
        let config = dirs::config_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cannot determine the config directory"))?;
        Ok(config.join("autostart").join(format!("{APP_ID}.desktop")))
    }

    fn exec(launcher: &Path) -> String {
        format!("{} --silent", desktop::exec_arg(&launcher.to_string_lossy()))
    }

    pub fn status(launcher: &Path) -> io::Result<AutostartStatus> {
        status_at(&entry_path()?, launcher)
    }

    pub fn enable(launcher: &Path) -> io::Result<()> {
        enable_at(&entry_path()?, launcher)
    }

    /// 文件被用户删除就视为关闭
    pub fn disable() -> io::Result<()> {
        match fs::remove_file(entry_path()?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub(super) fn status_at(path: &Path, launcher: &Path) -> io::Result<AutostartStatus> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AutostartStatus::Off),
            Err(e) => return Err(e),
        };
        let disabled = desktop::get(&text, "Hidden") == Some("true")
            || desktop::get(&text, "X-GNOME-Autostart-enabled") == Some("false");
        if disabled {
            return Ok(AutostartStatus::DisabledBySystem);
        }
        Ok(AutostartStatus::On { current: desktop::get(&text, "Exec") == Some(exec(launcher).as_str()) })
    }

    pub(super) fn enable_at(path: &Path, launcher: &Path) -> io::Result<()> {
        let text = desktop::render(&[
            ("Type", "Application"),
            ("Name", APP_NAME),
            ("Exec", &exec(launcher)),
            ("Icon", APP_ID),
            ("Terminal", "false"),
            ("X-GNOME-Autostart-enabled", "true"),
        ]);
        desktop::write_file(path, &text)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::linux::{enable_at, status_at};
    use super::*;

    #[test]
    fn desktop_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("autostart").join("app.desktop");
        let launcher = Path::new("/home/u/Apps/Clash Master.AppImage");
        assert_eq!(status_at(&path, launcher).unwrap(), AutostartStatus::Off);

        enable_at(&path, launcher).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Exec=\"/home/u/Apps/Clash Master.AppImage\" --silent\n"), "{text}");
        assert_eq!(status_at(&path, launcher).unwrap(), AutostartStatus::On { current: true });
        assert_eq!(status_at(&path, Path::new("/opt/clash-master")).unwrap(), AutostartStatus::On { current: false });

        std::fs::write(&path, text.replace("X-GNOME-Autostart-enabled=true", "X-GNOME-Autostart-enabled=false"))
            .unwrap();
        assert_eq!(status_at(&path, launcher).unwrap(), AutostartStatus::DisabledBySystem);
    }
}
