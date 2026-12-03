//! 命令行（docs/07-platform.md §6.1）

use std::ffi::OsString;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// 启动时不打开主窗口
    pub silent: bool,
    pub show: bool,
    /// Action 名的 kebab-case 形式，例如 `toggle-system-proxy`
    pub action: Option<String>,
    pub quit: bool,
    /// clash:// 或 clash-master:// 链接
    pub url: Option<String>,
    /// 由旧进程拉起：抢锁失败时重试，而不是转发给旧实例
    pub relaunch: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    Run(Args),
    Help,
    Version,
}

pub const USAGE: &str = "\
Usage: clash-master [OPTIONS] [URL]

Options:
  --silent          start without opening the main window
  --show            show the main window (default)
  --action <NAME>   ask the running instance to perform an action, e.g. toggle-system-proxy
  --quit            ask the running instance to quit
  -h, --help        print this help
  -V, --version     print the version
";

/// `args` 不含程序名
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Parsed, String> {
    let mut parsed = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.into_string().map_err(|a| format!("invalid argument: {}", a.to_string_lossy()))?;
        match arg.as_str() {
            "--silent" => parsed.silent = true,
            "--show" => parsed.show = true,
            "--quit" => parsed.quit = true,
            "--relaunch" => parsed.relaunch = true,
            "--action" => {
                let name = args.next().and_then(|a| a.into_string().ok()).ok_or("--action requires a name")?;
                parsed.action = Some(name);
            }
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            _ => {
                if let Some(name) = arg.strip_prefix("--action=") {
                    parsed.action = Some(name.to_owned());
                } else if arg.starts_with('-') {
                    return Err(format!("unknown option: {arg}"));
                } else {
                    // 浏览器打开链接时只会传这一个参数；多个时以最后一个为准
                    parsed.url = Some(arg);
                }
            }
        }
    }
    Ok(Parsed::Run(parsed))
}

impl Args {
    /// 转发给主实例的参数
    pub fn to_argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if self.silent {
            argv.push("--silent".to_owned());
        }
        if self.show {
            argv.push("--show".to_owned());
        }
        if let Some(action) = &self.action {
            argv.extend(["--action".to_owned(), action.clone()]);
        }
        if self.quit {
            argv.push("--quit".to_owned());
        }
        if let Some(url) = &self.url {
            argv.push(url.clone());
        }
        argv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Args, String> {
        match parse(args.iter().map(OsString::from))? {
            Parsed::Run(args) => Ok(args),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses() {
        assert_eq!(run(&[]).unwrap(), Args::default());
        let args = run(&["--silent", "--action", "mode-rule", "clash://install-config?url=x"]).unwrap();
        assert!(args.silent);
        assert_eq!(args.action.as_deref(), Some("mode-rule"));
        assert_eq!(args.url.as_deref(), Some("clash://install-config?url=x"));
        assert_eq!(run(&["--action=quit"]).unwrap().action.as_deref(), Some("quit"));
        assert!(run(&["--action"]).is_err());
        assert!(run(&["--bogus"]).is_err());
        assert_eq!(parse(["--version"].map(OsString::from)), Ok(Parsed::Version));
    }

    #[test]
    fn round_trips() {
        let args = Args {
            show: true,
            action: Some("toggle-tun".into()),
            quit: true,
            url: Some("clash-master://x".into()),
            ..Args::default()
        };
        assert_eq!(run(&args.to_argv().iter().map(String::as_str).collect::<Vec<_>>()).unwrap(), args);
    }
}
