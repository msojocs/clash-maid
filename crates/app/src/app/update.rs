//! 应用更新检查的界面（docs/07-platform.md §9）：发现新版本时弹出对话框，给出更新说明和发布页链接。
//! 放在全局：定时检查的结果要等窗口打开后再显示

use std::cell::Cell;
use std::sync::Arc;

use cg_core::AppCore;
use cg_core::core::manager::ServiceHealth;
use cg_core::updater::AppUpdate;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, ImageCacheError, ImageSource, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Task, Window, div, px,
};
use rust_i18n::t;

use super::notify::{self, Alert, Level};
use super::{models, window};
use crate::fmt;

const DIALOG_WIDTH: f32 = 600.;
const NOTES_HEIGHT: f32 = 320.;

pub struct AppUpdateModel {
    core: AppCore,
    /// 正在手动检查
    checking: Option<Task<()>>,
    /// 最近一次检查的结果
    latest: Option<AppUpdate>,
    /// 定时检查发现新版本时没有窗口，等窗口打开后显示
    pending: Option<AppUpdate>,
}

impl AppUpdateModel {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self { core: core.clone(), checking: None, latest: None, pending: None })
    }

    pub fn checking(&self) -> bool {
        self.checking.is_some()
    }

    /// 最近一次检查的结果，只在渠道与检查时相同时有效
    pub fn latest(&self) -> Option<&AppUpdate> {
        self.latest.as_ref()
    }

    /// 手动检查：有新版本时总是显示，即使用户跳过过它
    pub fn check(&mut self, cx: &mut Context<Self>) {
        if self.checking.is_some() {
            return;
        }
        let task = self.core.check_app_update();
        self.checking = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.checking = None;
                match result {
                    Ok(update) => {
                        if update.available() {
                            show(update.clone(), cx);
                        } else {
                            notify::success(t!("update.up_to_date"), cx);
                        }
                        this.latest = Some(update);
                    }
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

/// 定时检查发现了新版本。窗口不在前台时另发系统通知，点击通知打开窗口
pub fn found(update: AppUpdate, cx: &mut App) {
    tracing::info!(version = %update.latest, "a new version is available");
    if !window::is_active(cx) {
        Alert::new("app-update", Level::Info, t!("update.notification_body"))
            .title(t!("update.title", version = update.latest))
            .show(cx);
    }
    let model = models(cx).app_update.clone();
    let has_window = window::handle(cx).is_some();
    model.update(cx, |model, cx| {
        model.latest = Some(update.clone());
        if !has_window {
            model.pending = Some(update.clone());
        }
        cx.notify();
    });
    if has_window {
        show(update, cx);
    }
}

/// 窗口打开后显示等待中的新版本
pub fn show_pending(cx: &mut App) {
    let model = models(cx).app_update.clone();
    if let Some(update) = model.update(cx, |model, _| model.pending.take()) {
        show(update, cx);
    }
}

/// 打开更新对话框。可能在视图的回调里调用，等当前更新结束
pub fn show(update: AppUpdate, cx: &mut App) {
    cx.defer(move |cx| {
        let Some(handle) = window::handle(cx) else { return };
        let _ = handle.update(cx, move |_, window, cx| {
            let title = SharedString::from(t!("update.title", version = update.latest));
            let view = cx.new(|cx| UpdateDialog { update, download: cx.focus_handle() });
            let initial_focus = Cell::new(true);
            window.open_dialog(cx, move |dialog, window, cx| {
                // 默认聚焦“前往下载”，回车不会误点“跳过此版本”
                if initial_focus.replace(false) {
                    let download = view.read(cx).download.clone();
                    download.focus(window, cx);
                }
                dialog.title(title.clone()).w(px(DIALOG_WIDTH)).overlay_closable(false).child(view.clone())
            });
        });
    });
}

struct UpdateDialog {
    update: AppUpdate,
    download: FocusHandle,
}

impl UpdateDialog {
    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.open_url(&self.update.page);
        window.close_dialog(cx);
    }

    fn skip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = super::core(cx).skip_app_update(self.update.latest.clone());
        cx.spawn(async move |_, cx| {
            if let Err(e) = task.await {
                cx.update(|cx| notify::core_error(&e, cx));
            }
        })
        .detach();
        window.close_dialog(cx);
    }
}

/// 更新后要重新安装服务：服务已经装好时提醒
fn service_installed(cx: &App) -> bool {
    matches!(
        models(cx).run.read(cx).get().service,
        ServiceHealth::Ready | ServiceHealth::Unauthorized | ServiceHealth::VersionMismatch { .. }
    )
}

fn notes_view(notes: &str) -> TextView {
    TextView::markdown("app-update-notes", SharedString::from(notes.to_owned()))
        .selectable(true)
        // 只打开网页链接
        .link(|link, _| (link.url.starts_with("https://") || link.url.starts_with("http://")).then(|| link.clone()))
        // 不加载图片：不经过内核代理，也会让说明里的任意地址知道本机的 IP
        .image_source(|_| {
            ImageSource::Custom(Arc::new(|_, _| {
                Some(Err(ImageCacheError::Asset("images in the release notes are not loaded".into())))
            }))
        })
}

impl Render for UpdateDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let update = &self.update;
        let mut versions = t!("update.versions", current = update.current, latest = update.latest).into_owned();
        if let Some(date) = update.pub_date {
            versions.push_str(" · ");
            versions.push_str(&t!("update.published", date = fmt::date(date)));
        }
        let notes = if update.notes.is_empty() {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(t!("update.no_notes")))
                .into_any_element()
        } else {
            div()
                .id("app-update-notes-scroll")
                .max_h(px(NOTES_HEIGHT))
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .overflow_y_scrollbar()
                .child(notes_view(&update.notes))
                .into_any_element()
        };
        let footer = DialogFooter::new()
            .child(
                Button::new("skip-app-update")
                    .ghost()
                    .cursor_pointer()
                    .label(SharedString::from(t!("update.skip")))
                    .on_click(cx.listener(|this, _, window, cx| this.skip(window, cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("remind-app-update")
                    .cursor_pointer()
                    .label(SharedString::from(t!("update.later")))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("download-app-update")
                    .primary()
                    .cursor_pointer()
                    .track_focus(&self.download)
                    .label(SharedString::from(t!("update.download")))
                    .on_click(cx.listener(|this, _, window, cx| this.download(window, cx))),
            );
        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(theme.muted_foreground).child(SharedString::from(versions)))
            .child(notes)
            .when(update.service_protocol_changed() && service_installed(cx), |this| {
                this.child(div().text_sm().text_color(theme.warning).child(SharedString::from(t!("update.service"))))
            })
            .child(footer)
    }
}
