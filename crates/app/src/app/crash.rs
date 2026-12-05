//! 上次运行时的崩溃记录（docs/07-platform.md §8.4）：启动时提示一次，可以一键导出诊断信息

use cm_config::settings::Page;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::{App, SharedString, Styled as _};
use rust_i18n::t;

use super::notify::{Alert, Level};
use super::{core, diagnostics, window};
use crate::command::Command;

/// 有新的崩溃记录时提示：主窗口打开时显示在窗口里并带“导出诊断信息”按钮，否则发系统通知
pub fn offer(cx: &mut App) {
    let core = core(cx);
    let reported = core.app_state().borrow().reported_panic.clone();
    let logs = cm_core::crash::unreported(&core.paths().logs_dir(), reported.as_deref());
    let Some(newest) = logs.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()) else {
        return;
    };
    tracing::info!(count = logs.len(), newest, "found crash records");
    core.update_state({
        let newest = newest.clone();
        move |s| s.reported_panic = Some(newest)
    })
    .detach();

    let title = t!("crash.title").into_owned();
    let shown = window::handle(cx).is_some_and(|handle| {
        let (title, body) = (title.clone(), t!("crash.body", file = newest).into_owned());
        handle
            .update(cx, |_, window, cx| {
                let notification = Notification::warning(body).title(title).action(|_, _, cx| {
                    Button::new("crash-export-diagnostics")
                        .primary()
                        .cursor_pointer()
                        .label(SharedString::from(t!("settings.advanced.diagnostics")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss(window, cx);
                            diagnostics::export(window, cx);
                        }))
                });
                window.push_notification(notification, cx);
            })
            .is_ok()
    });
    if !shown {
        Alert::new("crash", Level::Warning, t!("crash.body_system", file = newest))
            .title(title)
            .action(Command::Go(Page::Settings), t!("notify.open_settings"))
            .show(cx);
    }
}
