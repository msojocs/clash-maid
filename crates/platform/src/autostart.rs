//! 开机自启（docs/07-platform.md §5）。
//!
//! Windows 写 `HKCU\…\Run`，Linux 写 `$XDG_CONFIG_HOME/autostart/<APP_ID>.desktop`，
//! macOS 写 `~/Library/LaunchAgents/<APP_ID>.plist`，都带 `--silent`。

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

#[cfg(target_os = "linux")]
pub use self::linux::{disable, enable, status};

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "macos")]
pub use self::macos::{disable, enable, status};

#[cfg(any(target_os = "macos", test))]
mod macos {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::APP_ID;

    #[cfg(target_os = "macos")]
    fn entry_path() -> io::Result<PathBuf> {
        let home = dirs::home_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cannot determine the home directory"))?;
        Ok(home.join("Library/LaunchAgents").join(format!("{APP_ID}.plist")))
    }

    #[cfg(target_os = "macos")]
    pub fn status(launcher: &Path) -> io::Result<AutostartStatus> {
        status_at(&entry_path()?, launcher)
    }

    #[cfg(target_os = "macos")]
    pub fn enable(launcher: &Path) -> io::Result<()> {
        enable_at(&entry_path()?, launcher)
    }

    /// 文件被用户删除就视为关闭
    #[cfg(target_os = "macos")]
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
        if is_disabled(&text) {
            return Ok(AutostartStatus::DisabledBySystem);
        }
        let current = first_program_arg(&text).is_some_and(|arg| Path::new(&arg) == launcher);
        Ok(AutostartStatus::On { current })
    }

    pub(super) fn enable_at(path: &Path, launcher: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = render_plist(launcher);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    fn render_plist(launcher: &Path) -> String {
        let exe = escape_xml(&launcher.to_string_lossy());
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>{APP_ID}</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{exe}</string>\n\
             \t\t<string>--silent</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             \t<key>ProcessType</key>\n\
             \t<string>Interactive</string>\n\
             </dict>\n\
             </plist>\n"
        )
    }

    fn is_disabled(plist: &str) -> bool {
        let Some((_, rest)) = plist.split_once("<key>Disabled</key>") else { return false };
        rest.trim_start().starts_with("<true/>")
    }

    fn first_program_arg(plist: &str) -> Option<String> {
        let (_, rest) = plist.split_once("<key>ProgramArguments</key>")?;
        let (_, rest) = rest.split_once("<array>")?;
        let (_, rest) = rest.split_once("<string>")?;
        let (value, _) = rest.split_once("</string>")?;
        Some(unescape_xml(value))
    }

    fn escape_xml(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn unescape_xml(s: &str) -> String {
        s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("autostart").join("app.desktop");
        let launcher = Path::new("/home/u/Apps/Clash Maid.AppImage");
        assert_eq!(linux::status_at(&path, launcher).unwrap(), AutostartStatus::Off);

        linux::enable_at(&path, launcher).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Exec=\"/home/u/Apps/Clash Maid.AppImage\" --silent\n"), "{text}");
        assert_eq!(linux::status_at(&path, launcher).unwrap(), AutostartStatus::On { current: true });
        assert_eq!(
            linux::status_at(&path, Path::new("/opt/clash-maid")).unwrap(),
            AutostartStatus::On { current: false }
        );

        std::fs::write(&path, text.replace("X-GNOME-Autostart-enabled=true", "X-GNOME-Autostart-enabled=false"))
            .unwrap();
        assert_eq!(linux::status_at(&path, launcher).unwrap(), AutostartStatus::DisabledBySystem);
    }

    #[test]
    fn launch_agent_plist() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("LaunchAgents").join("app.plist");
        let launcher = Path::new("/Applications/Clash & Maid.app/Contents/MacOS/clash-maid");
        assert_eq!(macos::status_at(&path, launcher).unwrap(), AutostartStatus::Off);

        macos::enable_at(&path, launcher).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("<string>/Applications/Clash &amp; Maid.app/Contents/MacOS/clash-maid</string>"),
            "{text}"
        );
        assert_eq!(macos::status_at(&path, launcher).unwrap(), AutostartStatus::On { current: true });
        assert_eq!(
            macos::status_at(&path, Path::new("/Applications/Other.app/Contents/MacOS/clash-maid")).unwrap(),
            AutostartStatus::On { current: false }
        );

        std::fs::write(&path, text.replace("</dict>", "\t<key>Disabled</key>\n\t<true/>\n</dict>")).unwrap();
        assert_eq!(macos::status_at(&path, launcher).unwrap(), AutostartStatus::DisabledBySystem);
    }
}
