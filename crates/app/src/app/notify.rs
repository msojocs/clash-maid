//! 提示：主窗口打开时显示在窗口里，否则交给系统通知

use cg_core::CoreError;
use cg_core::events::NoticeLevel;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{App, SharedString, SystemNotification};
use rust_i18n::t;

use super::window;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Warning,
    Error,
}

impl From<NoticeLevel> for Level {
    fn from(level: NoticeLevel) -> Self {
        match level {
            NoticeLevel::Info => Self::Info,
            NoticeLevel::Warning => Self::Warning,
            NoticeLevel::Error => Self::Error,
        }
    }
}

pub fn show(level: Level, title: Option<SharedString>, message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    // 在视图的回调里调用时窗口正被借用，等当前更新结束再显示
    cx.defer(move |cx| show_now(level, title, message, cx));
}

fn show_now(level: Level, title: Option<SharedString>, message: SharedString, cx: &mut App) {
    let shown = window::handle(cx).is_some_and(|handle| {
        handle
            .update(cx, |_, window, cx| {
                let mut notification = match level {
                    Level::Info => Notification::info(message.clone()),
                    Level::Success => Notification::success(message.clone()),
                    Level::Warning => Notification::warning(message.clone()),
                    Level::Error => Notification::error(message.clone()),
                };
                if let Some(title) = title.clone() {
                    notification = notification.title(title);
                }
                window.push_notification(notification, cx);
            })
            .is_ok()
    });
    if !shown {
        // 系统通知只用于需要注意的事
        if level == Level::Success {
            return;
        }
        let (title, body) = match title {
            Some(title) => (title, message),
            None => (SharedString::from(cg_platform::APP_NAME), message),
        };
        cx.show_system_notification(SystemNotification { tag: title.clone(), title, body, actions: Vec::new() });
    }
}

pub fn success(message: impl Into<SharedString>, cx: &mut App) {
    show(Level::Success, None, message, cx);
}

pub fn warning(message: impl Into<SharedString>, cx: &mut App) {
    show(Level::Warning, None, message, cx);
}

/// 错误的标题是错误类型，正文是细节
pub fn core_error(error: &CoreError, cx: &mut App) {
    if error.is_cancelled() {
        return;
    }
    tracing::debug!("showing an error: {error}");
    show(Level::Error, Some(error_title(error).into()), error.detail.clone(), cx);
}

pub fn error_title(error: &CoreError) -> String {
    t!(error.kind.i18n_key()).into_owned()
}
