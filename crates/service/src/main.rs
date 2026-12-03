//! clash-master-service：以 root / LocalSystem 运行 mihomo 的特权服务（docs/03-service.md）

mod check;
mod cli;
mod controller;
mod daemon;
mod fsutil;
mod home;
mod install;
mod layout;
mod logs;
mod manifest;
mod process;
mod server;
mod supervisor;
#[cfg(all(test, unix))]
mod testutil;
mod users;
#[cfg(windows)]
mod winsec;

use std::path::Path;
use std::process::ExitCode;

use cg_service_ipc::{Owner, Request, Response};
use cli::Command;
use layout::Layout;
use users::AllowedUsers;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os().skip(1).map(|a| a.into_string()).collect();
    let cli = match args.map_err(|_| "arguments must be valid UTF-8".to_owned()).and_then(cli::parse) {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("error: {e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    #[cfg(windows)]
    if cli.command == Command::Run && cli.root.is_none() {
        return daemon::windows::dispatch();
    }
    tracing_subscriber::fmt().with_env_filter(log_filter()).with_writer(std::io::stderr).init();
    let layout = cli.root.as_deref().map_or_else(Layout::system, Layout::dev);
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(execute(cli.command, layout, cli.root.as_deref())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(command: Command, layout: Layout, root: Option<&Path>) -> Result<(), String> {
    if !matches!(command, Command::Run | Command::Status) && !layout.dev && !is_admin() {
        return Err(if cfg!(windows) {
            "this command must be run as an administrator".into()
        } else {
            "this command must be run as root (for example with sudo or pkexec)".into()
        });
    }
    let target = || {
        let exe = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .map_err(|e| format!("cannot locate this program: {e}"))?;
        Ok::<_, String>(match root {
            Some(root) => install::Target::dev(root, exe),
            None => install::Target::system(exe),
        })
    };
    match command {
        Command::AllowUser(user) => edit_users(&layout, |users| users.allow(user.clone())),
        Command::DenyUser(user) => edit_users(&layout, |users| users.deny(&user)),
        Command::CoreInstall(source) => {
            let entry = manifest::install(&layout, source.channel, &source.from, &source.sha256)
                .await
                .map_err(|e| format!("cannot install the core: {e}"))?;
            println!("installed {} {} ({})", source.channel.as_str(), entry.version, entry.sha256);
            Ok(())
        }
        Command::Status => status(&layout).await,
        Command::Run => {
            let stop = daemon::stop_signal().map_err(|e| format!("cannot handle signals: {e}"))?;
            daemon::run(layout, daemon::ready, stop).await
        }
        Command::Install { allow, core, geo, reset } => {
            let mut target = target()?;
            if reset {
                install::uninstall(&layout, &mut target).await?;
            }
            install::install(&layout, &mut target, &install::Options { allow, core, geo }).await
        }
        Command::Uninstall => install::uninstall(&layout, &mut target()?).await,
    }
}

fn is_admin() -> bool {
    #[cfg(unix)]
    // SAFETY: 没有前置条件
    return unsafe { libc::geteuid() } == 0;
    #[cfg(windows)]
    return winsec::is_elevated();
}

/// `RUST_LOG` 未设置时为 info
fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())
}

fn edit_users(layout: &Layout, edit: impl FnOnce(&mut AllowedUsers) -> bool) -> Result<(), String> {
    let path = layout.allowed_users();
    let mut users = AllowedUsers::load(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if edit(&mut users) {
        fsutil::create_private_dir(&layout.state, layout.dev).map_err(|e| e.to_string())?;
        users.save(&path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    let list: Vec<&str> = users.users.iter().map(|u| u.as_str()).collect();
    println!("allowed users: {}", if list.is_empty() { "(none)".to_owned() } else { list.join(", ") });
    Ok(())
}

async fn status(layout: &Layout) -> Result<(), String> {
    let mut client = cg_service_ipc::client::Client::connect(&layout.endpoint, VERSION)
        .await
        .map_err(|e| format!("cannot connect to {}: {e}", layout.endpoint))?;
    let status = match client.call(&Request::GetStatus).await.map_err(|e| e.to_string())? {
        Response::Status(status) => status,
        other => return Err(cg_service_ipc::client::unexpected(other).to_string()),
    };
    println!("service {} (protocol {})", status.service_version, status.protocol);
    println!("authorized: {}", if status.authorized { "yes" } else { "no" });
    let owner = match status.owner {
        Owner::None => "none",
        Owner::Caller => "you",
        Owner::Other => "another user",
    };
    println!("owner: {owner}");
    match status.core {
        Some(core) => println!("core: {} {} (pid {})", core.channel.as_str(), core.version, core.pid),
        None => println!("core: not running"),
    }
    Ok(())
}
