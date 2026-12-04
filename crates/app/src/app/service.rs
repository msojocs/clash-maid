//! 在应用里安装、修复、卸载服务（docs/03-service.md §7），以及接管另一个用户占用的服务（§5）。
//! 放在全局：关闭窗口不会丢掉结果，通知上的按钮也能发起

use std::rc::Rc;
use std::time::{Duration, Instant};

use cg_core::core::manager::{RunState, ServiceHealth};
use cg_core::core::service::CLIENT_VERSION;
use cg_core::core::service_admin::ServiceAction;
use cg_core::settings::Timing;
use cg_core::{AppCore, CoreError, ServiceOutcome};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, ParentElement as _, SharedString, Styled as _, Task, div, px,
};
use rust_i18n::t;

use super::notify::{self, Alert, Level};
use super::{models, window};
use crate::command::Command;

const DIALOG_WIDTH: f32 = 560.;
/// 同一件事可能同时报告几次（被接管的事件和正在进行的重载），这段时间里只询问一次是否接管
const TAKE_OVER_DEDUP: Duration = Duration::from_secs(2);

pub struct ServiceManager {
    core: AppCore,
    /// 这个构建带有服务程序
    available: bool,
    /// 正在运行的操作
    running: Option<(ServiceAction, Task<()>)>,
    /// 正在重新检查
    checking: Option<Task<()>>,
    /// 从 TUN 开关发起、还没有就绪：给出手动命令之后，重新检查时服务就绪就打开 TUN
    enable_tun: bool,
    /// 正在接管服务
    taking_over: Option<Task<()>>,
    /// 上一次询问是否接管的时间
    offered_at: Option<Instant>,
}

impl ServiceManager {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        let available = core.can_manage_service();
        cx.new(|_| Self {
            core: core.clone(),
            available,
            running: None,
            checking: None,
            enable_tun: false,
            taking_over: None,
            offered_at: None,
        })
    }

    pub fn available(&self) -> bool {
        self.available
    }

    pub fn running(&self) -> Option<ServiceAction> {
        self.running.as_ref().map(|(action, _)| *action)
    }

    pub fn checking(&self) -> bool {
        self.checking.is_some()
    }

    pub fn busy(&self) -> bool {
        self.running.is_some() || self.checking.is_some()
    }

    fn run(&mut self, action: ServiceAction, enable_tun: bool, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        tracing::info!(?action, "managing the service");
        self.enable_tun = false;
        let task = self.core.manage_service(action);
        let task = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                this.enable_tun = enable_tun && matches!(result, Ok(ServiceOutcome::Manual { .. }));
                cx.notify();
            });
            cx.update(|cx| match result {
                Ok(ServiceOutcome::Done(health)) => finished(action, &health, enable_tun, cx),
                Ok(ServiceOutcome::Manual { command }) => manual(command, cx),
                Err(e) => notify::core_error(&e, cx),
            });
        });
        self.running = Some((action, task));
        cx.notify();
    }

    /// 立即检查服务状态。`report`：把结果告诉用户（手动命令之后），否则只更新设置页上的状态
    pub fn check(&mut self, report: bool, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let task = self.core.check_service();
        self.checking = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let Ok(enable_tun) = this.update(cx, |this, cx| {
                this.checking = None;
                cx.notify();
                std::mem::take(&mut this.enable_tun)
            }) else {
                return;
            };
            cx.update(|cx| match result {
                Ok(ServiceHealth::Ready) if report => {
                    notify::success(t!("service.ready"), cx);
                    if enable_tun {
                        enable_tun_now(cx);
                    }
                }
                Ok(health) if report => not_ready(&health, cx),
                Ok(_) => {}
                Err(e) => notify::core_error(&e, cx),
            });
        }));
        cx.notify();
    }

    fn take_over(&mut self, cx: &mut Context<Self>) {
        if self.taking_over.is_some() {
            return;
        }
        tracing::info!("taking over the system service");
        let task = self.core.take_over_service();
        self.taking_over = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.taking_over = None;
                cx.notify();
            });
            cx.update(|cx| match result {
                Ok(()) => notify::success(t!("service.taken_over"), cx),
                Err(e) => notify::core_error(&e, cx),
            });
        }));
        cx.notify();
    }

    fn should_offer(&mut self) -> bool {
        let now = Instant::now();
        if self.taking_over.is_some() || self.offered_at.is_some_and(|at| now - at < TAKE_OVER_DEDUP) {
            return false;
        }
        self.offered_at = Some(now);
        true
    }
}

/// 服务被另一个用户占用（开启 TUN 时启动内核，或者内核被对方接管）：询问是否接管。
/// 主窗口在前台时直接打开对话框，否则发通知，通知上的按钮打开对话框
pub fn offer_take_over(error: &CoreError, cx: &mut App) {
    let model = models(cx).service.clone();
    if !model.update(cx, |model, _| model.should_offer()) {
        return;
    }
    if window::is_active(cx) {
        confirm_take_over(cx);
    } else {
        Alert::new("service-busy", Level::Error, t!("service.take_over_desc"))
            .title(notify::error_title(error))
            .action(Command::TakeOverService, t!("service.take_over"))
            .show(cx);
    }
}

/// 确认之后接管：服务停止另一个用户的内核，再启动这边的
pub fn confirm_take_over(cx: &mut App) {
    cx.defer(|cx| {
        let model = models(cx).service.clone();
        if model.read(cx).taking_over.is_some() {
            return;
        }
        window::show(cx);
        let Some(handle) = window::handle(cx) else { return };
        let _ = handle.update(cx, move |_, window, cx| {
            window.open_alert_dialog(cx, move |dialog, _, _| {
                let model = model.clone();
                dialog
                    .title(t!("service.take_over_title").into_owned())
                    .description(SharedString::from(t!("service.take_over_desc")))
                    .width(px(DIALOG_WIDTH))
                    .show_cancel(true)
                    .cancel_text(t!("service.take_over_later").into_owned())
                    .ok_text(t!("service.take_over").into_owned())
                    .ok_variant(ButtonVariant::Danger)
                    .on_ok(move |_, _, cx| {
                        model.update(cx, |model, cx| model.take_over(cx));
                        true
                    })
            });
        });
    });
}

/// 设置页和通知上的入口：确认之后以管理员身份运行
pub fn confirm(action: ServiceAction, cx: &mut App) {
    open_confirm(action, false, cx);
}

/// TUN 需要服务时打开 TUN 开关：说明之后安装，服务就绪后打开 TUN。这个构建没有服务程序时只提示
pub fn offer_for_tun(cx: &mut App) {
    if !models(cx).service.read(cx).available() {
        notify::warning(t!("core.tun_unavailable"), cx);
        return;
    }
    open_confirm(ServiceAction::Install, true, cx);
}

fn open_confirm(action: ServiceAction, for_tun: bool, cx: &mut App) {
    // 可能在窗口的回调里调用，等它结束再打开对话框
    cx.defer(move |cx| {
        let model = models(cx).service.clone();
        if model.read(cx).busy() {
            return;
        }
        let run = models(cx).run.read(cx).get().clone();
        let (title, body, ok) = confirm_texts(action, for_tun, &run);
        window::show(cx);
        let Some(handle) = window::handle(cx) else { return };
        let _ = handle.update(cx, move |_, window, cx| {
            window.open_alert_dialog(cx, move |dialog, _, cx| {
                let model = model.clone();
                let description = v_flex()
                    .gap_2()
                    .child(body.clone())
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(elevation_hint()));
                let variant =
                    if action == ServiceAction::Uninstall { ButtonVariant::Danger } else { ButtonVariant::Primary };
                dialog
                    .title(title.clone())
                    .description(description)
                    .width(px(DIALOG_WIDTH))
                    .show_cancel(true)
                    .ok_text(ok.clone())
                    .ok_variant(variant)
                    .on_ok(move |_, _, cx| {
                        model.update(cx, |model, cx| model.run(action, for_tun, cx));
                        true
                    })
            });
        });
    });
}

/// 对话框的标题、说明和确认按钮
fn confirm_texts(action: ServiceAction, for_tun: bool, run: &RunState) -> (SharedString, SharedString, SharedString) {
    let (title, body, ok) = match (action, &run.service) {
        (ServiceAction::Install, _) if for_tun => {
            (t!("service.tun_title"), t!("service.install_desc"), t!("service.install"))
        }
        (ServiceAction::Install, ServiceHealth::VersionMismatch { service, expected }) => (
            t!("service.update_title"),
            t!("service.update_desc", service = service, expected = expected),
            t!("service.update"),
        ),
        (ServiceAction::Install, ServiceHealth::Ready) => (
            t!("service.update_title"),
            t!(
                "service.update_desc",
                service = run.service_version.as_deref().unwrap_or("?"),
                expected = CLIENT_VERSION
            ),
            t!("service.update"),
        ),
        (ServiceAction::Install, ServiceHealth::Unauthorized) => {
            (t!("service.authorize_title"), t!("service.authorize_desc"), t!("service.authorize"))
        }
        (ServiceAction::Install, _) => (t!("service.install_title"), t!("service.install_desc"), t!("service.install")),
        (ServiceAction::Repair, _) => (t!("service.repair_title"), t!("service.repair_desc"), t!("service.repair")),
        (ServiceAction::Uninstall, _) => {
            (t!("service.uninstall_title"), t!("service.uninstall_desc"), t!("service.uninstall"))
        }
    };
    (title.into_owned().into(), body.into_owned().into(), ok.into_owned().into())
}

fn elevation_hint() -> SharedString {
    if cfg!(windows) { t!("service.elevation_windows") } else { t!("service.elevation_linux") }.into_owned().into()
}

fn finished(action: ServiceAction, health: &ServiceHealth, enable_tun: bool, cx: &mut App) {
    match (action, health) {
        (ServiceAction::Uninstall, _) => notify::success(t!("service.uninstalled"), cx),
        (_, ServiceHealth::Ready) => {
            let message = if action == ServiceAction::Repair { t!("service.repaired") } else { t!("service.ready") };
            notify::success(message, cx);
            if enable_tun {
                enable_tun_now(cx);
            }
        }
        (_, health) => not_ready(health, cx),
    }
}

/// 服务刚刚就绪，界面上的运行状态可能还没有更新，不经过 TUN 开关的检查
fn enable_tun_now(cx: &mut App) {
    crate::models::update_settings(cx, Timing::Immediate, |s| s.tun.enable = true);
}

fn not_ready(health: &ServiceHealth, cx: &mut App) {
    notify::show(Level::Warning, Some(t!("service.not_ready").into()), health_text(health, None), cx);
}

/// 没有认证代理：显示命令，用户在终端里运行之后重新检查
fn manual(command: String, cx: &mut App) {
    let model = models(cx).service.clone();
    let prompt = ManualPrompt {
        description: t!("service.manual_desc").into(),
        ok: t!("service.check_again").into(),
        on_ok: Rc::new(move |cx: &mut App| model.update(cx, |model, cx| model.check(true, cx))),
    };
    show_manual(command, prompt, cx);
}

/// 要在终端里运行的命令的说明和之后要做的事
pub struct ManualPrompt {
    pub description: SharedString,
    pub ok: SharedString,
    pub on_ok: Rc<dyn Fn(&mut App)>,
}

/// 没有认证代理时显示需要在终端里运行的命令，可以复制；运行之后由确认按钮继续
pub fn show_manual(command: String, prompt: ManualPrompt, cx: &mut App) {
    let command = SharedString::from(command);
    let Some(handle) = window::handle(cx) else {
        notify::show(Level::Warning, Some(t!("service.manual_title").into()), command, cx);
        return;
    };
    let _ = handle.update(cx, move |_, window, cx| {
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme();
            let copied = command.clone();
            let on_ok = prompt.on_ok.clone();
            let code = h_flex()
                .gap_2()
                .items_start()
                .p_2()
                .rounded(theme.radius)
                .bg(theme.muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.foreground)
                        .child(command.clone()),
                )
                .child(
                    Button::new("copy-service-command")
                        .xsmall()
                        .ghost()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Copy))
                        .tooltip(SharedString::from(t!("common.copy")))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.to_string()));
                            notify::success(t!("service.command_copied"), cx);
                        }),
                );
            let description = v_flex().gap_3().child(prompt.description.clone()).child(code);
            dialog
                .title(t!("service.manual_title").into_owned())
                .description(description)
                .width(px(DIALOG_WIDTH))
                .show_cancel(true)
                .cancel_text(t!("common.close").into_owned())
                .ok_text(prompt.ok.clone())
                .on_ok(move |_, _, cx| {
                    on_ok(cx);
                    true
                })
        });
    });
}

/// 服务状态的说明。`version`：服务报告的版本
pub fn health_text(health: &ServiceHealth, version: Option<&str>) -> String {
    match health {
        ServiceHealth::Unknown => t!("service.health_unknown").into_owned(),
        ServiceHealth::NotInstalled => t!("service.health_not_installed").into_owned(),
        ServiceHealth::Ready => match version {
            Some(v) if v != CLIENT_VERSION => t!("service.health_outdated", service = v, expected = CLIENT_VERSION),
            Some(v) => t!("service.health_ready_version", version = v),
            None => t!("service.health_ready"),
        }
        .into_owned(),
        ServiceHealth::Unauthorized => t!("service.health_unauthorized").into_owned(),
        ServiceHealth::VersionMismatch { service, expected } => {
            t!("service.health_mismatch", service = service, expected = expected).into_owned()
        }
        ServiceHealth::Unavailable(reason) => t!("service.health_unavailable", reason = reason).into_owned(),
    }
}

/// 设置页上的主要操作：没装时安装，版本不对时更新，没有授权时授权，装了但连不上时修复
pub fn primary_action(run: &RunState) -> Option<(ServiceAction, &'static str)> {
    match &run.service {
        ServiceHealth::NotInstalled => Some((ServiceAction::Install, "service.install")),
        ServiceHealth::VersionMismatch { .. } => Some((ServiceAction::Install, "service.update")),
        ServiceHealth::Ready if run.service_version.as_deref().is_some_and(|v| v != CLIENT_VERSION) => {
            Some((ServiceAction::Install, "service.update"))
        }
        ServiceHealth::Unauthorized => Some((ServiceAction::Install, "service.authorize")),
        ServiceHealth::Unavailable(_) => Some((ServiceAction::Repair, "service.repair")),
        ServiceHealth::Ready | ServiceHealth::Unknown => None,
    }
}
