//! 应用层：全局状态、启动流程、命令的执行（docs/06-ui.md §1、§6）

pub mod columns;
pub mod connections;
pub mod crash;
pub mod cvr_import;
pub mod diagnostics;
pub mod effects;
pub mod geo;
pub mod home;
pub mod hotkeys;
pub mod icons;
pub mod logs;
pub mod notify;
pub mod rules;
pub mod service;
pub mod tray_ctl;
pub mod unlock;
pub mod update;
pub mod upgrade;
pub mod window;

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use cm_config::settings::{EnvType, Page};
use cm_config::{AppSettings, ClashBase, Uid};
use cm_core::core::service_admin::ServiceAction;
use cm_core::events::CoreEvent;
use cm_core::profiles::download::Strategy;
use cm_core::profiles::{ImportOptions, ImportOutcome, UpdateOptions};
use cm_core::settings::Timing;
use cm_core::{AppCore, CoreTask, ErrorKind};
use cm_mihomo::TunnelMode;
use cm_platform::install::Install;
use gpui_kit::{App, ClipboardItem, Global, KeyBinding, SharedString, Task};
use rust_i18n::t;
use tokio::sync::{broadcast, mpsc};

use self::notify::{Alert, Level};
use self::window::MainWindow;
use crate::cli::{self, Args, Parsed};
use crate::command::Command;
use crate::models::{self, Applied, Models};
use crate::tray::Tray;
use crate::tray::model::mode_label;

/// 静默启动后等这么久还没有托盘，就打开窗口，免得应用不可见
const TRAY_GRACE: Duration = Duration::from_secs(10);

pub struct AppGlobal {
    pub core: AppCore,
    pub models: Models,
    pub install: Install,
    pub window: Option<MainWindow>,
    /// 主窗口正在异步打开中，避免重复创建
    pub window_opening: bool,
    /// 关闭窗口时的页面，重新打开时回到这里
    pub last_page: Option<Page>,
    pub tray: Option<Tray>,
    /// 托盘图标实际可见（Linux 上取决于是否有 StatusNotifier 宿主）
    pub tray_available: bool,
    tray_rebuild: Option<Task<()>>,
    /// 已经发过系统通知的定时更新失败，重试时不再重复
    alerted_failures: HashSet<Uid>,
    quitting: bool,
}

impl Global for AppGlobal {}

pub fn core(cx: &App) -> AppCore {
    cx.global::<AppGlobal>().core.clone()
}

pub fn models(cx: &App) -> &Models {
    &cx.global::<AppGlobal>().models
}

pub struct Startup {
    pub core: AppCore,
    pub install: Install,
    pub args: Args,
    /// 数据目录是新建的
    pub first_run: bool,
    /// 后来启动的实例转发过来的命令行
    pub instances: mpsc::UnboundedReceiver<Vec<String>>,
    /// macOS LaunchServices 通过 open-url 传来的链接
    pub open_urls: mpsc::UnboundedReceiver<Vec<String>>,
}

pub fn init(startup: Startup, cx: &mut App) {
    let Startup { core, install, args, first_run, instances, open_urls } = startup;
    gpui_kit::init(cx);
    // 保证所有加载转圈动画持续旋转：Windows 关闭系统“动画效果”时 gpui-base 默认会冻结 Spinner 动画
    gpui_kit::base::set_reduce_motion_preference(gpui_kit::base::ReduceMotionPreference::Allow, cx);
    // 按钮 loading 内置的 Spinner 默认用 8 辐对称的 loader.svg，换成圆弧 loader-circle.svg 旋转反馈更清晰
    gpui_kit::component::set_icon_resolver(cx, |path, _| {
        (path == "icons/loader.svg").then(|| "icons/loader-circle.svg".into())
    });
    cx.set_app_identity(cm_platform::APP_ID, cm_platform::APP_NAME);

    let models = Models::new(&core, cx);
    cx.set_global(AppGlobal {
        core: core.clone(),
        models,
        install,
        window: None,
        window_opening: false,
        last_page: None,
        tray: None,
        tray_available: false,
        tray_rebuild: None,
        alerted_failures: HashSet::new(),
        quitting: false,
    });

    notify::init(cx);
    effects::init(cx);
    hotkeys::init(cx);
    bind_keys(cx);
    #[cfg(target_os = "macos")]
    init_macos_menus(cx);
    tray_ctl::init(cx);
    window::watch_closed(cx);
    watch_events(core.events(), cx);
    listen_instances(instances, cx);
    listen_urls(open_urls, cx);
    register_scheme(cx);

    // 正常的退出流程已经恢复过系统代理；这里兜底注销、关机等直接结束的情况
    let sysproxy = core.sysproxy().clone();
    cx.on_app_quit(move |cx| {
        let quitting = cx.global::<AppGlobal>().quitting;
        let sysproxy = sysproxy.clone();
        async move {
            if !quitting && let Err(e) = sysproxy.restore_blocking() {
                tracing::warn!("cannot restore the system proxy: {e}");
            }
        }
    })
    .detach();

    let silent = !args.show && (args.silent || models::settings(cx).general.silent_start);
    if silent {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(TRAY_GRACE).await;
            cx.update(|cx| {
                let global = cx.global::<AppGlobal>();
                if !global.tray_available && global.window.is_none() {
                    tracing::info!("no tray icon is visible, opening the window");
                    window::show(cx);
                }
            });
        })
        .detach();
    } else {
        window::show(cx);
    }
    if first_run {
        cvr_import::offer(cx);
    }
    crash::offer(cx);

    cx.spawn(async move |cx| {
        if let Err(e) = core.boot().await {
            tracing::warn!("boot failed: {e}");
            cx.update(|cx| notify::core_error(&e, cx));
        }
    })
    .detach();

    handle_args(&args, false, cx);
}

gpui_kit::actions!(
    clash_maid,
    [
        GoHome,
        GoProxies,
        GoProfiles,
        GoConnections,
        GoRules,
        GoLogs,
        GoTests,
        GoSettings,
        Refresh,
        Quit,
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        ToggleFullScreen,
        HideApp,
        HideOthers,
        ShowAll,
    ]
);

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-1", GoHome, None),
        KeyBinding::new("ctrl-2", GoProxies, None),
        KeyBinding::new("ctrl-3", GoProfiles, None),
        KeyBinding::new("ctrl-4", GoConnections, None),
        KeyBinding::new("ctrl-5", GoRules, None),
        KeyBinding::new("ctrl-6", GoLogs, None),
        KeyBinding::new("ctrl-7", GoTests, None),
        KeyBinding::new("ctrl-8", GoSettings, None),
        KeyBinding::new("ctrl-,", GoSettings, None),
        KeyBinding::new("f5", Refresh, None),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-w", CloseWindow, None),
    ]);
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-1", GoHome, None),
        KeyBinding::new("cmd-2", GoProxies, None),
        KeyBinding::new("cmd-3", GoProfiles, None),
        KeyBinding::new("cmd-4", GoConnections, None),
        KeyBinding::new("cmd-5", GoRules, None),
        KeyBinding::new("cmd-6", GoLogs, None),
        KeyBinding::new("cmd-7", GoTests, None),
        KeyBinding::new("cmd-8", GoSettings, None),
        KeyBinding::new("cmd-,", GoSettings, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
    ]);
    cx.on_action(|_: &GoHome, cx| run(Command::Go(Page::Home), cx));
    cx.on_action(|_: &GoProxies, cx| run(Command::Go(Page::Proxies), cx));
    cx.on_action(|_: &GoProfiles, cx| run(Command::Go(Page::Profiles), cx));
    cx.on_action(|_: &GoConnections, cx| run(Command::Go(Page::Connections), cx));
    cx.on_action(|_: &GoRules, cx| run(Command::Go(Page::Rules), cx));
    cx.on_action(|_: &GoLogs, cx| run(Command::Go(Page::Logs), cx));
    cx.on_action(|_: &GoTests, cx| run(Command::Go(Page::Tests), cx));
    cx.on_action(|_: &GoSettings, cx| run(Command::Go(Page::Settings), cx));
    cx.on_action(|_: &Refresh, cx| core(cx).proxies().refresh().detach());
    cx.on_action(|_: &Quit, cx| run(Command::Quit, cx));
    cx.on_action(|_: &CloseWindow, cx| run(Command::CloseMainWindow, cx));
    #[cfg(target_os = "macos")]
    {
        cx.on_action(|_: &MinimizeWindow, cx| window::minimize(cx));
        cx.on_action(|_: &ZoomWindow, cx| window::zoom(cx));
        cx.on_action(|_: &ToggleFullScreen, cx| window::toggle_fullscreen(cx));
        cx.on_action(|_: &HideApp, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    }
}

/// 注册 macOS 原生应用菜单与 Window 菜单。
/// 没有 `NSApp.mainMenu` 时，全屏下鼠标移至屏幕顶部无法滑出系统菜单栏与窗口控制顶栏。
#[cfg(target_os = "macos")]
fn init_macos_menus(cx: &mut App) {
    use gpui_kit::{Menu, MenuItem, SystemMenuType};

    cx.set_menus([
        Menu::new(cm_platform::APP_NAME).items([
            MenuItem::action(t!("nav.settings").into_owned(), GoSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(format!("Hide {}", cm_platform::APP_NAME), HideApp),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action(t!("tray.quit").into_owned(), Quit),
        ]),
        // gpui-pre-macos 识别名称为 "Window" 的菜单并调用 `setWindowsMenu:`
        Menu::new("Window").items([
            MenuItem::action("Minimize", MinimizeWindow),
            MenuItem::action("Zoom", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
            MenuItem::separator(),
            MenuItem::action("Close", CloseWindow),
        ]),
    ]);
}

/// 执行一个应用级命令。快捷键等回调里窗口正被借用，所以推迟到当前更新结束
pub fn run(command: Command, cx: &mut App) {
    cx.defer(move |cx| run_now(command, false, cx));
}

/// 快捷键触发的命令，包括 Wayland 下在桌面环境里绑定的 `--action`。
/// 开启了 `hotkeys.notify` 时，切换开关或模式成功后提示新状态
pub fn run_shortcut(command: Command, cx: &mut App) {
    cx.defer(move |cx| run_now(command, true, cx));
}

fn run_now(command: Command, shortcut: bool, cx: &mut App) {
    tracing::debug!(command = command.name(), "running a command");
    let core = core(cx);
    match command {
        Command::Quit => quit(cx),
        Command::ShowWindow => window::show(cx),
        Command::ToggleWindow => window::toggle(cx),
        Command::CloseMainWindow => window::close(cx),
        Command::Go(page) => window::go(page, cx),
        Command::ToggleSystemProxy => {
            let enable = !models::settings(cx).system_proxy.enable;
            let state = if enable { t!("notify.sysproxy_on") } else { t!("notify.sysproxy_off") };
            set_system_proxy_then(enable, announce(shortcut, state, cx), cx);
        }
        Command::ToggleTun => {
            let enable = !models::settings(cx).tun.enable;
            let state = if enable { t!("notify.tun_on") } else { t!("notify.tun_off") };
            set_tun_then(enable, announce(shortcut, state, cx), cx);
        }
        Command::InstallService => service::confirm(ServiceAction::Install, cx),
        Command::TakeOverService => service::confirm_take_over(cx),
        Command::ResumeSysproxyGuard => {
            let task = core.resume_sysproxy_guard();
            spawn_result(cx, async move { task.await.map(|()| Some(t!("notify.guard_resumed").into_owned())) });
        }
        Command::ModeRule | Command::ModeGlobal | Command::ModeDirect => {
            let mode = match command {
                Command::ModeGlobal => TunnelMode::Global,
                Command::ModeDirect => TunnelMode::Direct,
                _ => TunnelMode::Rule,
            };
            let state = t!("notify.mode", mode = mode_label(mode.as_str()));
            set_mode_then(mode, announce(shortcut, state, cx), cx);
        }
        Command::RestartCore => {
            let task = core.restart_core();
            spawn_result(cx, async move { task.await.map(|_| Some(t!("core.restarted").into_owned())) });
        }
        Command::ReloadConfig => {
            let task = core.reload_settings();
            spawn_result(cx, async move { task.await.map(|()| Some(t!("toast.settings_reloaded").into_owned())) });
        }
        Command::UpdateCurrentProfile => match core.profiles().get().current.clone() {
            Some(uid) => update_profile(uid, cx),
            None => notify::warning(t!("profiles.no_current"), cx),
        },
        Command::UpdateAllProfiles => update_all_profiles(cx).detach(),
        Command::CloseAllConnections => {
            let task = core.call(|client| async move { client.close_all_connections().await });
            spawn_result(cx, async move { task.await.map(|()| Some(t!("toast.connections_closed").into_owned())) });
        }
        Command::CopyProxyEnv => copy_proxy_env(cx),
    }
}

/// 在前台等待一个 CoreTask：成功时显示返回的消息，失败时显示错误
fn spawn_result(cx: &mut App, task: impl Future<Output = cm_core::Result<Option<String>>> + 'static) {
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(Some(message)) => notify::success(message, cx),
            Ok(None) => {}
            Err(e) => notify::core_error(&e, cx),
        });
    })
    .detach();
}

pub fn start_core(cx: &mut App) {
    let task = core(cx).start_core();
    spawn_result(cx, async move { task.await.map(|()| None) });
}

pub fn set_system_proxy(enable: bool, cx: &mut App) {
    set_system_proxy_then(enable, None, cx);
}

fn set_system_proxy_then(enable: bool, applied: Option<Applied>, cx: &mut App) {
    let edit = move |s: &mut AppSettings| s.system_proxy.enable = enable;
    models::update_settings_then(cx, Timing::Immediate, edit, applied);
}

pub fn set_tun(enable: bool, cx: &mut App) {
    set_tun_then(enable, None, cx);
}

fn set_tun_then(enable: bool, applied: Option<Applied>, cx: &mut App) {
    if enable && !models(cx).run.read(cx).get().tun_capable {
        service::offer_for_tun(cx);
        return;
    }
    models::update_settings_then(cx, Timing::Immediate, move |s: &mut AppSettings| s.tun.enable = enable, applied);
}

pub fn set_mode(mode: TunnelMode, cx: &mut App) {
    set_mode_then(mode, None, cx);
}

fn set_mode_then(mode: TunnelMode, applied: Option<Applied>, cx: &mut App) {
    let edit = move |base: &mut ClashBase| {
        base.0.insert("mode".into(), mode.as_str().into());
    };
    models::update_base_then(cx, Timing::Immediate, edit, applied);
}

/// 快捷键切换之后的提示（hotkeys.notify）
fn announce(shortcut: bool, state: Cow<'static, str>, cx: &App) -> Option<Applied> {
    if !shortcut || !models::settings(cx).hotkeys.notify {
        return None;
    }
    let state = SharedString::from(state.into_owned());
    Some(Box::new(move |cx| Alert::new("hotkey-toggle", Level::Info, state).show(cx)))
}

pub fn select_proxy(group: String, node: String, cx: &mut App) {
    let task = core(cx).proxies().select(&group, &node);
    spawn_result(cx, async move { task.await.map(|()| None) });
}

pub fn close_connection(id: String, cx: &mut App) {
    let task = core(cx).call(move |client| async move { client.close_connection(&id).await });
    spawn_result(cx, async move { task.await.map(|()| None) });
}

pub fn use_profile(uid: Uid, cx: &mut App) {
    let switching = models(cx).switching_profile.clone();
    if switching.read(cx).is_some() {
        return;
    }
    let core = core(cx);
    let profiles = core.profiles().get();
    if profiles.current.as_ref() == Some(&uid) {
        return;
    }
    let name = profiles.find(uid.as_str()).map(|p| p.name.clone()).unwrap_or_default();
    switching.update(cx, |s, cx| {
        *s = Some(uid.clone());
        cx.notify();
    });
    let task = core.profiles().set_current(uid);
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            switching.update(cx, |s, cx| {
                *s = None;
                cx.notify();
            });
            match result {
                Ok(_) => notify::success(t!("profiles.activated", name = name), cx),
                Err(e) => notify::core_error(&e, cx),
            }
        });
    })
    .detach();
}

pub fn update_profile(uid: Uid, cx: &mut App) {
    update_profile_via(uid, None, cx);
}

/// `strategy` 为 None 时按订阅的选项下载
pub fn update_profile_via(uid: Uid, strategy: Option<Strategy>, cx: &mut App) {
    let core = core(cx);
    let name = core.profiles().get().find(uid.as_str()).map(|p| p.name.clone()).unwrap_or_default();
    let task = core.profiles().update(uid, UpdateOptions { strategy, ..Default::default() });
    spawn_result(cx, async move { task.await.map(|_| Some(t!("profiles.updated", name = name).into_owned())) });
}

pub fn update_all_profiles(cx: &mut App) -> Task<()> {
    let task = core(cx).profiles().update_all();
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(results) => {
                let failed: Vec<_> = results.iter().filter_map(|(_, r)| r.as_ref().err()).collect();
                let ok = results.len() - failed.len();
                let message = t!("profiles.updated_all", ok = ok, failed = failed.len());
                if failed.is_empty() {
                    notify::success(message, cx);
                } else {
                    let detail: Vec<_> = failed.iter().map(|e| e.to_string()).collect();
                    notify::show(Level::Warning, Some(message.into_owned().into()), detail.join("\n"), cx);
                }
            }
            Err(e) => notify::core_error(&e, cx),
        });
    })
}

/// 导入订阅链接，返回的任务在导入结束（无论成败）时完成
pub fn import_url(url: String, name: Option<String>, cx: &mut App) -> Task<()> {
    let task = core(cx).profiles().import_url(url, ImportOptions { name, ..Default::default() });
    report_import(task, cx)
}

/// 复制本地文件导入为本地订阅，返回的任务在导入结束（无论成败）时完成
pub fn import_file(path: PathBuf, cx: &mut App) -> Task<()> {
    let task = core(cx).profiles().import_file(path, ImportOptions::default());
    report_import(task, cx)
}

fn report_import(task: CoreTask<ImportOutcome>, cx: &mut App) -> Task<()> {
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| match result {
            Ok(outcome) => {
                let name = core(cx).profiles().get().find(outcome.uid.as_str()).map(|p| p.name.clone());
                notify::success(t!("profiles.imported", name = name.unwrap_or_default()), cx);
                if let Some(Err(e)) = outcome.activation {
                    notify::show(Level::Warning, Some(t!("profiles.activation_failed").into()), e.detail, cx);
                }
            }
            Err(e) => notify::core_error(&e, cx),
        });
    })
}

fn copy_proxy_env(cx: &mut App) {
    let settings = models::settings(cx);
    let base = models::base(cx);
    let ports = &settings.core.ports;
    let port = [(ports.mixed, "mixed-port"), (ports.http, "port")]
        .into_iter()
        .find_map(|(enabled, key)| if enabled { base.port(key) } else { None });
    let Some(port) = port else {
        notify::warning(t!("toast.no_proxy_port"), cx);
        return;
    };
    let text = proxy_env(settings.general.env_type, port);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    notify::success(t!("toast.copied_env"), cx);
}

fn proxy_env(env: EnvType, port: u16) -> String {
    let http = format!("http://127.0.0.1:{port}");
    let socks = format!("socks5://127.0.0.1:{port}");
    match env {
        EnvType::Bash => format!("export https_proxy={http} http_proxy={http} all_proxy={socks}"),
        EnvType::Fish => format!("set -gx https_proxy {http}; set -gx http_proxy {http}; set -gx all_proxy {socks}"),
        EnvType::Cmd => format!("set https_proxy={http}&&set http_proxy={http}&&set all_proxy={socks}"),
        EnvType::Powershell => {
            format!("$env:HTTPS_PROXY=\"{http}\"; $env:HTTP_PROXY=\"{http}\"; $env:ALL_PROXY=\"{socks}\"")
        }
        EnvType::Nushell => {
            format!("load-env {{https_proxy: \"{http}\", http_proxy: \"{http}\", all_proxy: \"{socks}\"}}")
        }
    }
}

/// 停止内核、恢复系统代理，然后退出
pub fn quit(cx: &mut App) {
    let global = cx.global_mut::<AppGlobal>();
    if global.quitting {
        return;
    }
    global.quitting = true;
    tracing::info!("quitting");
    let core = core(cx);
    let (settings, base) = (models(cx).settings.clone(), models(cx).base.clone());
    settings.update(cx, |settings, cx| settings.flush(cx));
    base.update(cx, |base, cx| base.flush(cx));
    if let Some(view) = window::view(cx) {
        view.update(cx, |view, cx| view.set_quitting(cx));
    }
    // 关闭按钮的回调里窗口正被借用，等它返回再读窗口状态
    cx.spawn(async move |cx| {
        let edit = cx.update(|cx| {
            let handle = window::handle(cx)?;
            handle.update(cx, |_, window, cx| window::state_edit(window, cx)).ok()
        });
        if let Some(edit) = edit
            && let Err(e) = core.update_state(edit).await
        {
            tracing::warn!("cannot save the window state: {e}");
        }
        let _ = core.shutdown().await;
        cx.update(|cx| {
            tray_ctl::shutdown(cx);
            cx.quit();
        });
    })
    .detach();
}

fn watch_events(mut events: broadcast::Receiver<CoreEvent>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            match events.recv().await {
                Ok(event) => cx.update(|cx| on_event(event, cx)),
                Err(broadcast::error::RecvError::Lagged(n)) => tracing::debug!(n, "missed core events"),
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .detach();
}

fn on_event(event: CoreEvent, cx: &mut App) {
    match event {
        CoreEvent::CoreCrashed { error, attempt } => {
            notify::show(Level::Warning, Some(t!("core.crashed_toast", n = attempt).into()), error.detail, cx);
        }
        CoreEvent::CoreFailed { error, .. } if error.kind == ErrorKind::ServiceBusy => {
            service::offer_take_over(&error, cx);
        }
        CoreEvent::CoreFailed { error, last_output } => {
            let mut detail = error.detail;
            if let Some(line) = last_output.last() {
                detail.push('\n');
                detail.push_str(line);
            }
            Alert::new("core-failed", Level::Error, detail)
                .title(t!("core.failed_toast"))
                .action(Command::Go(Page::Logs), t!("notify.view_logs"))
                .action(Command::RestartCore, t!("notify.retry"))
                .show(cx);
        }
        CoreEvent::CoreRecovered => notify::success(t!("core.recovered"), cx),
        CoreEvent::TunUnavailable => {
            let service = models(cx).service.read(cx);
            // 安装、修复服务期间内核暂时直接运行，服务就绪后 TUN 自己恢复
            if service.busy() {
                return;
            }
            let alert = Alert::new("tun-unavailable", Level::Warning, t!("core.tun_unavailable"));
            if service.available() {
                alert.action(Command::InstallService, t!("service.install_button")).show(cx);
            } else {
                alert.show(cx);
            }
        }
        CoreEvent::Notice(notice) if notice.key == cm_core::sysproxy::CONTENDED_NOTICE => {
            Alert::new("sysproxy-guard", Level::Warning, t!("notify.guard_paused_body"))
                .title(t!(notice.key))
                .action(Command::ResumeSysproxyGuard, t!("notify.resume_guard"))
                .show(cx);
        }
        CoreEvent::Notice(notice) => {
            let title: SharedString = t!(notice.key).into_owned().into();
            if notice.detail.is_empty() {
                notify::show(notice.level.into(), None, title, cx);
            } else {
                notify::show(notice.level.into(), Some(title), notice.detail, cx);
            }
        }
        CoreEvent::ProfileTaskFinished { uid, scheduled: true, result } => on_scheduled_update(uid, result, cx),
        CoreEvent::AppUpdateAvailable(available) => update::found(*available, cx),
        CoreEvent::ProfileTaskStarted { .. } | CoreEvent::ProfileTaskFinished { .. } | CoreEvent::ConfigApplied(_) => {}
    }
}

/// 定时更新的结果只在没有窗口时发系统通知（有窗口时订阅卡片上能看到）。
/// 失败只通知一次，重试时不重复；之后成功时再通知一次
fn on_scheduled_update(uid: Uid, result: cm_core::Result<()>, cx: &mut App) {
    let has_window = window::handle(cx).is_some();
    let name = core(cx).profiles().get().find(uid.as_str()).map(|p| p.name.clone());
    let name = name.unwrap_or_else(|| uid.to_string());
    let tag = format!("profile-{uid}");
    let alerted = &mut cx.global_mut::<AppGlobal>().alerted_failures;
    match result {
        Err(e) if e.is_cancelled() => {}
        Err(e) => {
            if !has_window && alerted.insert(uid) {
                Alert::new(tag, Level::Error, e.detail)
                    .title(t!("notify.profile_update_failed", name = name))
                    .action(Command::Go(Page::Profiles), t!("notify.open_profiles"))
                    .show(cx);
            }
        }
        Ok(()) => {
            if alerted.remove(&uid) && !has_window {
                Alert::new(tag, Level::Success, t!("profiles.updated", name = name)).show(cx);
            }
        }
    }
}

fn listen_instances(mut rx: mpsc::UnboundedReceiver<Vec<String>>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(argv) = rx.recv().await {
            tracing::info!(?argv, "received arguments from another instance");
            cx.update(|cx| match cli::parse(argv.into_iter().map(Into::into)) {
                Ok(Parsed::Run(args)) => handle_args(&args, true, cx),
                Ok(_) => window::show(cx),
                Err(e) => tracing::warn!("invalid arguments from another instance: {e}"),
            });
        }
    })
    .detach();
}

fn listen_urls(mut rx: mpsc::UnboundedReceiver<Vec<String>>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(urls) = rx.recv().await {
            tracing::info!(?urls, "received URLs from the system");
            cx.update(|cx| {
                for link in urls {
                    handle_url(&link, cx);
                }
            });
        }
    })
    .detach();
}

/// 处理命令行里的动作。`forwarded` 表示来自后启动的实例：什么都没有指定时显示窗口
fn handle_args(args: &Args, forwarded: bool, cx: &mut App) {
    if args.quit {
        run(Command::Quit, cx);
        return;
    }
    let mut acted = false;
    if let Some(name) = &args.action {
        match Command::from_name(name) {
            Some(command) => run_shortcut(command, cx),
            None => tracing::warn!(name, "unknown action"),
        }
        acted = true;
    }
    if let Some(url) = &args.url {
        handle_url(url, cx);
        acted = true;
    }
    if forwarded && (args.show || (!acted && !args.silent)) {
        window::show(cx);
    }
}

/// `clash://install-config?url=…&name=…`
fn handle_url(link: &str, cx: &mut App) {
    let Ok(parsed) = url::Url::parse(link) else {
        tracing::warn!(link, "invalid link");
        return;
    };
    let scheme = parsed.scheme();
    if !(scheme == cm_platform::scheme::SHARED_SCHEME || scheme == cm_platform::scheme::OWN_SCHEME)
        || parsed.host_str() != Some("install-config")
    {
        tracing::warn!(link, "unsupported link");
        return;
    }
    let mut url = None;
    let mut name = None;
    for (key, value) in parsed.query_pairs() {
        match &*key {
            "url" => url = Some(value.into_owned()),
            "name" => name = Some(value.into_owned()).filter(|n| !n.trim().is_empty()),
            _ => {}
        }
    }
    let Some(url) = url.filter(|u| u.starts_with("http://") || u.starts_with("https://")) else {
        notify::warning(t!("profiles.invalid_url"), cx);
        return;
    };
    window::go(Page::Profiles, cx);
    import_url(url, name, cx).detach();
}

/// 安装包没有登记 URL scheme 时由应用自己登记；开发构建不登记。Linux 上的 AppImage 和 tar 包要先在设置页
/// 集成到桌面，程序换了位置时更新桌面文件
fn register_scheme(cx: &mut App) {
    let install = &cx.global::<AppGlobal>().install;
    if install.kind == cm_platform::install::InstallKind::Unknown || install.kind.is_packaged() {
        return;
    }
    let launcher = install.launcher.clone();
    core(cx).rt().spawn_blocking(move || {
        #[cfg(target_os = "linux")]
        {
            use cm_platform::scheme::{self, Integration};
            match scheme::integration(&launcher) {
                Integration::None => return,
                Integration::Current => {}
                Integration::Stale => {
                    if let Err(e) = scheme::integrate(&launcher) {
                        tracing::warn!("cannot update the desktop entry: {e}");
                        return;
                    }
                }
            }
        }
        if let Err(e) = cm_platform::scheme::ensure_registered(&launcher) {
            tracing::warn!("cannot register the URL schemes: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_proxy_env() {
        assert_eq!(
            proxy_env(EnvType::Bash, 7890),
            "export https_proxy=http://127.0.0.1:7890 http_proxy=http://127.0.0.1:7890 all_proxy=socks5://127.0.0.1:7890"
        );
        assert!(proxy_env(EnvType::Powershell, 1).starts_with("$env:HTTPS_PROXY=\"http://127.0.0.1:1\""));
        assert!(proxy_env(EnvType::Nushell, 1).starts_with("load-env {https_proxy:"));
    }
}
