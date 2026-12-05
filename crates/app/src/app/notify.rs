//! 提示：主窗口打开时显示在窗口里，否则交给系统通知（docs/07-platform.md §7.1）

use cm_core::events::NoticeLevel;
use cm_core::{CoreError, ErrorKind};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::notification::Notification;
use gpui_kit::{App, SharedString, SystemNotification, SystemNotificationAction};
use rust_i18n::t;

use super::window;
use crate::command::Command;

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

/// 点系统通知上的按钮时执行按钮对应的命令，点正文时打开主窗口。
/// gpui-component 也注册了这个回调，但只处理它自己发的系统通知；本应用不经过它发系统通知，所以直接替换
pub fn init(cx: &mut App) {
    cx.on_system_notification_response(|response, cx| {
        let command = match &response.action_id {
            Some(id) => Command::from_name(id),
            None => Some(Command::ShowWindow),
        };
        match command {
            Some(command) => super::run(command, cx),
            None => tracing::warn!(tag = %response.tag, action = ?response.action_id, "unknown notification action"),
        }
    });
}

pub fn show(level: Level, title: Option<SharedString>, message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    // 在视图的回调里调用时窗口正被借用，等当前更新结束再显示
    cx.defer(move |cx| show_now(level, title, message, cx));
}

fn show_now(level: Level, title: Option<SharedString>, message: SharedString, cx: &mut App) {
    // 系统通知只用于需要注意的事
    if toast(level, title.clone(), message.clone(), cx) || level == Level::Success {
        return;
    }
    let tag = title.clone().unwrap_or_else(|| cm_platform::APP_NAME.into());
    system(tag, title, message, Vec::new(), cx);
}

/// 显示在主窗口里；没有窗口时返回 false
fn toast(level: Level, title: Option<SharedString>, message: SharedString, cx: &mut App) -> bool {
    let Some(handle) = window::handle(cx) else { return false };
    handle
        .update(cx, |_, window, cx| {
            let mut notification = match level {
                Level::Info => Notification::info(message),
                Level::Success => Notification::success(message),
                Level::Warning => Notification::warning(message),
                Level::Error => Notification::error(message),
            };
            if let Some(title) = title {
                notification = notification.title(title);
            }
            window.push_notification(notification, cx);
        })
        .is_ok()
}

fn system(
    tag: SharedString,
    title: Option<SharedString>,
    body: SharedString,
    actions: Vec<SystemNotificationAction>,
    cx: &mut App,
) {
    let title = title.unwrap_or_else(|| cm_platform::APP_NAME.into());
    cx.show_system_notification(SystemNotification { tag, title, body, actions });
}

/// 需要用户注意的事：主窗口在前台时显示在窗口里，否则发系统通知。
/// 相同 tag 的系统通知替换旧的（Linux 的通知服务做不到，会叠在一起）
pub struct Alert {
    tag: SharedString,
    level: Level,
    title: Option<SharedString>,
    body: SharedString,
    actions: Vec<SystemNotificationAction>,
}

impl Alert {
    pub fn new(tag: impl Into<SharedString>, level: Level, body: impl Into<SharedString>) -> Self {
        Self { tag: tag.into(), level, title: None, body: body.into(), actions: Vec::new() }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// 系统通知上的按钮。不是所有通知服务都显示按钮，所以按钮只是捷径
    pub fn action(mut self, command: Command, label: impl Into<SharedString>) -> Self {
        self.actions.push(SystemNotificationAction { id: command.name().into(), label: label.into() });
        self
    }

    pub fn show(self, cx: &mut App) {
        cx.defer(move |cx| {
            if !(window::is_active(cx) && toast(self.level, self.title.clone(), self.body.clone(), cx)) {
                system(self.tag, self.title, self.body, self.actions, cx);
            }
        });
    }
}

pub fn success(message: impl Into<SharedString>, cx: &mut App) {
    show(Level::Success, None, message, cx);
}

pub fn warning(message: impl Into<SharedString>, cx: &mut App) {
    show(Level::Warning, None, message, cx);
}

/// 错误的标题是错误类型，正文是细节。服务被另一个用户占用时询问是否接管
pub fn core_error(error: &CoreError, cx: &mut App) {
    if error.is_cancelled() {
        return;
    }
    tracing::debug!("showing an error: {error}");
    if error.kind == ErrorKind::ServiceBusy {
        super::service::offer_take_over(error, cx);
        return;
    }
    show(Level::Error, Some(error_title(error).into()), error.detail.clone(), cx);
}

pub fn error_title(error: &CoreError) -> String {
    t!(error.kind.i18n_key()).into_owned()
}
