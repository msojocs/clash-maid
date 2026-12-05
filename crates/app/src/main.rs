//! clash-maid：基于 GPUI Kit 的 mihomo 桌面客户端（docs/01-overview.md）

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod assets;
mod cli;
mod command;
mod fmt;
mod i18n;
mod models;
mod theme;
mod tray;
mod views;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use cg_config::AppPaths;
use cg_config::settings::LoggingSettings;
use cg_core::{AppCore, Bundled, crash, logging};
use cg_platform::install::{Install, InstallKind};
use cg_platform::single_instance::SingleInstance;
use gpui_kit::QuitMode;

use crate::app::Startup;
use crate::assets::AppAssets;
use crate::cli::{Args, Parsed};

rust_i18n::i18n!("locales", fallback = "en");

/// `--relaunch`：等旧进程退出、释放锁的时间
const RELAUNCH_WAIT: Duration = Duration::from_secs(10);
/// `--quit`：等主实例停止内核、退出的时间。安装程序靠它确认文件不再被占用
const QUIT_WAIT: Duration = Duration::from_secs(20);
/// 退出时等待运行时里剩余任务的时间
const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let args = match cli::parse(std::env::args_os().skip(1)) {
        Ok(Parsed::Run(args)) => args,
        Ok(Parsed::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("{} {}", cg_platform::APP_NAME, env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clash-maid: {e:#}");
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> anyhow::Result<()> {
    let paths = AppPaths::resolve()?;
    if args.quit && !paths.data_dir().exists() {
        // 从没运行过，也就没有要退出的实例；卸载程序调用时不留下空的数据目录
        return Ok(());
    }
    paths.ensure()?;

    let instance = SingleInstance::new(paths.data_dir(), paths.runtime_dir())?;
    let wait = if args.relaunch { RELAUNCH_WAIT } else { Duration::ZERO };
    let Some(lock) = instance.lock(wait)? else {
        // 已有主实例：把参数交给它
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(instance.forward(&args.to_argv()))
            .map_err(|e| anyhow::anyhow!("another instance is running but did not respond: {e}"))?;
        // 主实例退出时才释放锁
        if args.quit && instance.lock(QUIT_WAIT)?.is_none() {
            anyhow::bail!("the running instance did not quit within {} seconds", QUIT_WAIT.as_secs());
        }
        return Ok(());
    };
    if args.quit {
        // 没有在运行的实例，不需要退出
        return Ok(());
    }

    logging::init(&paths.logs_dir(), &LoggingSettings::default());
    crash::install_hook(paths.logs_dir(), format!("{} {}", cg_platform::APP_NAME, env!("CARGO_PKG_VERSION")));
    tracing::info!(version = env!("CARGO_PKG_VERSION"), data = %paths.data_dir().display(), "starting");
    cg_core::ensure_crypto_provider();

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("cg-rt").enable_all().build()?;
    let install = Install::detect()?;
    tracing::info!(kind = install.kind.as_str(), dir = %install.dir.display(), "install detected");
    let bundled = bundled(&install);

    let (core, report) = rt.block_on(AppCore::start(paths, bundled, rt.handle()))?;
    if report.first_run {
        tracing::info!("first run");
    }
    for (path, load) in &report.loads {
        tracing::warn!(path = %path.display(), ?load, "configuration file needs attention");
    }
    let instances = rt.block_on(instance.listen(&lock))?;

    let application = gpui_kit::application().with_assets(AppAssets).with_quit_mode(QuitMode::Explicit);
    application.on_reopen(|cx| {
        if cx.try_global::<app::AppGlobal>().is_some() {
            app::window::show(cx);
        }
    });
    let (url_tx, open_urls) = tokio::sync::mpsc::unbounded_channel();
    application.on_open_urls(move |urls| {
        let _ = url_tx.send(urls);
    });
    application.run(move |cx| {
        app::init(Startup { core, install, args, first_run: report.first_run, instances, open_urls }, cx);
    });

    rt.shutdown_timeout(RUNTIME_SHUTDOWN);
    drop(lock);
    Ok(())
}

/// 安装目录里的内核和服务程序。开发构建另外查找 `cargo xtask fetch-core` 下载到 `<workspace>/target/cores` 的内核
fn bundled(install: &Install) -> Bundled {
    let mut bundled = Bundled::in_install_dir(&install.dir);
    bundled.install_kind = install.kind;
    bundled.stage_service = install.kind == InstallKind::AppImage;
    if cfg!(debug_assertions) {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        bundled.core_dirs.push(workspace.join("target").join("cores"));
    }
    bundled
}
