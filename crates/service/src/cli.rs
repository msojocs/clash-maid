//! 命令行（docs/03-service.md §2）。参数很少，手写解析，避免为特权程序引入更多依赖

use std::path::PathBuf;

use cg_service_ipc::CoreChannel;

use crate::users::UserId;

pub const USAGE: &str = "\
usage: clash-gpui-service <command> [options]

commands:
  run                         run the service (started by the service manager)
  install --allow <user> [--core <file> --sha256 <hex>] [--channel stable|alpha] [--geo <dir>]
                              install or repair the service and allow <user> to use it
  uninstall [--keep-package-files]
  allow-user <user>           allow another user to use the service
  deny-user <user>
  core install --from <file> --sha256 <hex> [--channel stable|alpha]
                              add or replace a trusted core
  status                      query the running service

<user> is a uid on Linux and a SID on Windows.

options:
  --root <dir>   keep all state under <dir> and run without privileges (development only)
";

#[derive(Debug, PartialEq, Eq)]
pub struct Cli {
    pub command: Command,
    pub root: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run,
    Install { allow: UserId, core: Option<CoreSource>, geo: Option<PathBuf> },
    Uninstall { keep_package_files: bool },
    AllowUser(UserId),
    DenyUser(UserId),
    CoreInstall(CoreSource),
    Status,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoreSource {
    pub channel: CoreChannel,
    pub from: PathBuf,
    pub sha256: String,
}

const VALUE_OPTIONS: &[&str] = &["--root", "--allow", "--core", "--from", "--sha256", "--channel", "--geo"];
const FLAG_OPTIONS: &[&str] = &["--keep-package-files"];

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Cli, String> {
    let mut words = Vec::new();
    let mut options: Vec<(&'static str, Option<String>)> = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            words.push(arg);
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        if let Some(&name) = VALUE_OPTIONS.iter().find(|o| **o == name) {
            let value = inline.or_else(|| args.next()).ok_or_else(|| format!("{name} needs a value"))?;
            options.push((name, Some(value)));
        } else if let Some(&name) = FLAG_OPTIONS.iter().find(|o| **o == name) {
            if inline.is_some() {
                return Err(format!("{name} does not take a value"));
            }
            options.push((name, None));
        } else {
            return Err(format!("unknown option {name}"));
        }
    }
    let mut options = Options(options);
    let root = options.take("--root").map(PathBuf::from);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let command = match words.as_slice() {
        ["run"] => Command::Run,
        ["install"] => {
            let allow = user(&options.take("--allow").ok_or("install needs --allow <user>")?)?;
            let core = match options.take("--core") {
                Some(from) => Some(core_source(&mut options, from)?),
                None => None,
            };
            Command::Install { allow, core, geo: options.take("--geo").map(PathBuf::from) }
        }
        ["uninstall"] => Command::Uninstall { keep_package_files: options.flag("--keep-package-files") },
        ["allow-user", id] => Command::AllowUser(user(id)?),
        ["deny-user", id] => Command::DenyUser(user(id)?),
        ["core", "install"] => {
            let from = options.take("--from").ok_or("core install needs --from <file>")?;
            Command::CoreInstall(core_source(&mut options, from)?)
        }
        ["status"] => Command::Status,
        [] => return Err("missing command".into()),
        _ => return Err(format!("unknown command {:?}", words.join(" "))),
    };
    if let Some((name, _)) = options.0.first() {
        return Err(format!("{name} cannot be used here"));
    }
    Ok(Cli { command, root })
}

struct Options(Vec<(&'static str, Option<String>)>);

impl Options {
    fn take(&mut self, name: &str) -> Option<String> {
        let index = self.0.iter().position(|(n, _)| *n == name)?;
        self.0.remove(index).1
    }

    fn flag(&mut self, name: &str) -> bool {
        let before = self.0.len();
        self.0.retain(|(n, _)| *n != name);
        before != self.0.len()
    }
}

fn core_source(options: &mut Options, from: String) -> Result<CoreSource, String> {
    let sha256 = options.take("--sha256").ok_or("the core needs --sha256 <hex>")?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("--sha256 must be 64 hexadecimal digits".into());
    }
    let channel = match options.take("--channel").as_deref() {
        None | Some("stable") => CoreChannel::Stable,
        Some("alpha") => CoreChannel::Alpha,
        Some(other) => return Err(format!("unknown channel {other:?}")),
    };
    Ok(CoreSource { channel, from: PathBuf::from(from), sha256: sha256.to_ascii_lowercase() })
}

fn user(id: &str) -> Result<UserId, String> {
    UserId::parse(id).ok_or_else(|| format!("invalid user {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &str) -> Result<Cli, String> {
        parse(args.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn parses_commands() {
        let id = if cfg!(windows) { "S-1-5-21-1-2-3-1000" } else { "1000" };
        let sha = "AB".repeat(32);
        assert_eq!(run("run").unwrap(), Cli { command: Command::Run, root: None });
        assert_eq!(
            run("run --root=/tmp/x").unwrap(),
            Cli { command: Command::Run, root: Some(PathBuf::from("/tmp/x")) }
        );
        assert_eq!(
            run(&format!("install --allow {id} --core /c --sha256 {sha} --channel alpha --geo /g")).unwrap().command,
            Command::Install {
                allow: UserId::parse(id).unwrap(),
                core: Some(CoreSource { channel: CoreChannel::Alpha, from: "/c".into(), sha256: "ab".repeat(32) }),
                geo: Some("/g".into()),
            }
        );
        assert_eq!(
            run(&format!("--root /r core install --sha256 {sha} --from /c")).unwrap(),
            Cli {
                command: Command::CoreInstall(CoreSource {
                    channel: CoreChannel::Stable,
                    from: "/c".into(),
                    sha256: "ab".repeat(32)
                }),
                root: Some("/r".into()),
            }
        );
        assert_eq!(
            run("uninstall --keep-package-files").unwrap().command,
            Command::Uninstall { keep_package_files: true }
        );
        assert_eq!(run(&format!("deny-user {id}")).unwrap().command, Command::DenyUser(UserId::parse(id).unwrap()));
    }

    #[test]
    fn rejects_bad_arguments() {
        for (args, error) in [
            ("", "missing command"),
            ("start", "unknown command"),
            ("run --force", "unknown option"),
            ("run --root", "needs a value"),
            ("run --geo /g", "cannot be used here"),
            ("install", "needs --allow"),
            ("allow-user ../x", "invalid user"),
            ("core install --from /c --sha256 12", "64 hexadecimal"),
            ("uninstall --keep-package-files=1", "does not take a value"),
        ] {
            let e = run(args).unwrap_err();
            assert!(e.contains(error), "{args:?}: {e}");
        }
    }
}
