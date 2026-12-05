//! 应用更新检查与软件内后台下载的界面（docs/07-platform.md §9）：
//! 放在全局：定时检查结果等窗口打开后再显示；后台下载在关闭对话框或主窗口后继续进行。

use std::cell::Cell;
use std::sync::Arc;

use cm_core::AppCore;
use cm_core::core::manager::ServiceHealth;
use cm_core::updater::{AppUpdate, AppUpdateProgress, DownloadedUpdate};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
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
    progress: AppUpdateProgress,
    /// 正在检查或后台下载。drop 会取消下载
    task: Option<Task<()>>,
    /// 最近一次检查的结果
    latest: Option<AppUpdate>,
    /// 已经下载并校验通过的安装包
    downloaded: Option<DownloadedUpdate>,
    /// 定时检查发现新版本时没有窗口，等窗口打开后显示
    pending: Option<AppUpdate>,
}

impl AppUpdateModel {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        let mut rx = core.app_update_progress();
        let progress = rx.borrow_and_update().clone();
        let entity = cx.new(|_| Self {
            core: core.clone(),
            progress,
            task: None,
            latest: None,
            downloaded: None,
            pending: None,
        });
        let weak = entity.downgrade();
        cx.spawn(async move |cx| {
            while rx.changed().await.is_ok() {
                let progress = rx.borrow_and_update().clone();
                let updated = weak.update(cx, |this, cx| {
                    this.progress = progress;
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        entity
    }

    pub fn progress(&self) -> &AppUpdateProgress {
        &self.progress
    }

    pub fn checking(&self) -> bool {
        matches!(self.progress, AppUpdateProgress::Checking)
    }

    /// 取消之后后台还要一会儿才停下，以进度为准
    pub fn busy(&self) -> bool {
        self.task.is_some() || self.progress != AppUpdateProgress::Idle
    }

    /// 最近一次检查的结果，只在渠道与检查时相同时有效
    pub fn latest(&self) -> Option<&AppUpdate> {
        self.latest.as_ref()
    }

    /// 指定版本是否已经在软件内下载完成
    pub fn downloaded_for(&self, version: &str) -> Option<&DownloadedUpdate> {
        self.downloaded.as_ref().filter(|d| d.version == version)
    }

    /// 手动检查：有新版本时总是显示，即使用户跳过过它
    pub fn check(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let task = self.core.check_app_update();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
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

    /// 在软件内后台下载安装包；关闭对话框或主窗口不会中断下载
    pub fn download(&mut self, update: AppUpdate, cx: &mut Context<Self>) {
        if self.busy() || update.artifact.is_none() {
            return;
        }
        let task = self.core.download_app_update(update.clone());
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(done) => {
                        let version = done.version.clone();
                        this.downloaded = Some(done);
                        if window::is_active(cx) {
                            notify::success(t!("update.downloaded", version = version), cx);
                        } else {
                            Alert::new("app-update-ready", Level::Info, t!("update.ready_notification_body"))
                                .title(t!("update.ready_notification_title", version = version))
                                .show(cx);
                        }
                    }
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 取消正在进行的后台下载
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if matches!(self.progress, AppUpdateProgress::Downloading { .. } | AppUpdateProgress::Verifying { .. }) {
            tracing::info!("cancelling the app update download");
            self.task = None;
            cx.notify();
        }
    }

    /// 获取指定版本已下载安装包的本地路径
    pub fn downloaded_path(&self, version: &str) -> Option<std::path::PathBuf> {
        self.downloaded_for(version).map(|d| d.path.clone())
    }
}

/// 用系统默认方式打开已下载的安装包
pub fn open_downloaded(version: &str, cx: &mut App) {
    if let Some(path) = models(cx).app_update.read(cx).downloaded_path(version) {
        cx.open_with_system(&path);
    }
}

/// 在文件管理器中定位已下载的安装包
pub fn reveal_downloaded(version: &str, cx: &mut App) {
    if let Some(path) = models(cx).app_update.read(cx).downloaded_path(version) {
        cx.reveal_path(&path);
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
            let view = cx.new(|cx| {
                let model = models(cx).app_update.clone();
                cx.observe(&model, |_, _, cx| cx.notify()).detach();
                UpdateDialog { update, primary: cx.focus_handle() }
            });
            let initial_focus = Cell::new(true);
            window.open_dialog(cx, move |dialog, window, cx| {
                // 默认聚焦主操作按钮，回车不会误点“跳过此版本”
                if initial_focus.replace(false) {
                    let primary = view.read(cx).primary.clone();
                    primary.focus(window, cx);
                }
                dialog.title(title.clone()).w(px(DIALOG_WIDTH)).overlay_closable(false).child(view.clone())
            });
        });
    });
}

struct UpdateDialog {
    update: AppUpdate,
    primary: FocusHandle,
}

impl UpdateDialog {
    fn start_download(&mut self, cx: &mut Context<Self>) {
        let update = self.update.clone();
        models(cx).app_update.clone().update(cx, |model, cx| model.download(update, cx));
    }

    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        models(cx).app_update.clone().update(cx, |model, cx| model.cancel(cx));
    }

    fn open_installer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let version = self.update.latest.clone();
        open_downloaded(&version, cx);
        window.close_dialog(cx);
    }

    fn reveal_installer(&mut self, cx: &mut Context<Self>) {
        let version = self.update.latest.clone();
        reveal_downloaded(&version, cx);
    }

    fn open_release_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let model = models(cx).app_update.read(cx);
        let progress = model.progress().clone();
        let downloaded = model.downloaded_for(&update.latest).cloned();
        let is_downloading = matches!(
            &progress,
            AppUpdateProgress::Downloading { version, .. } | AppUpdateProgress::Verifying { version }
                if version == &update.latest
        );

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

        let status_bar = match &progress {
            AppUpdateProgress::Downloading { version, received, total } if version == &update.latest => {
                let bytes = match total {
                    Some(total) => format!("{} / {}", fmt::bytes(*received), fmt::bytes(*total)),
                    None => fmt::bytes(*received),
                };
                let percent = total.filter(|t| *t > 0).map_or(0.0, |t| *received as f32 / t as f32 * 100.0);
                let label = t!("update.downloading", version = version, progress = bytes);
                Some(
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(label))
                                .when(total.is_some_and(|t| t > 0), |this| {
                                    this.child(SharedString::from(format!("{:.0}%", percent.min(100.0))))
                                }),
                        )
                        .child(Progress::new("app-update-dialog-progress").xsmall().value(percent))
                        .into_any_element(),
                )
            }
            AppUpdateProgress::Verifying { version } if version == &update.latest => Some(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(t!("update.verifying", version = version))),
                    )
                    .child(Progress::new("app-update-dialog-progress").xsmall().value(100.0))
                    .into_any_element(),
            ),
            _ => downloaded.as_ref().map(|done| {
                let file = done.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                div()
                    .text_sm()
                    .text_color(theme.success)
                    .child(SharedString::from(t!("update.ready_file", file = file)))
                    .into_any_element()
            }),
        };

        let footer = if is_downloading {
            DialogFooter::new()
                .child(
                    Button::new("cancel-app-update")
                        .ghost()
                        .cursor_pointer()
                        .label(SharedString::from(t!("update.cancel_download")))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_download(cx))),
                )
                .child(div().flex_1())
                .child(
                    Button::new("background-app-update")
                        .primary()
                        .cursor_pointer()
                        .track_focus(&self.primary)
                        .label(SharedString::from(t!("update.background")))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
        } else if downloaded.is_some() {
            DialogFooter::new()
                .child(
                    Button::new("reveal-app-update")
                        .ghost()
                        .cursor_pointer()
                        .label(SharedString::from(t!("update.reveal_file")))
                        .on_click(cx.listener(|this, _, _, cx| this.reveal_installer(cx))),
                )
                .child(div().flex_1())
                .child(
                    Button::new("install-later-app-update")
                        .cursor_pointer()
                        .label(SharedString::from(t!("update.install_later")))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    Button::new("open-app-update")
                        .primary()
                        .cursor_pointer()
                        .track_focus(&self.primary)
                        .label(SharedString::from(t!("update.open_installer")))
                        .on_click(cx.listener(|this, _, window, cx| this.open_installer(window, cx))),
                )
        } else if update.artifact.is_some() {
            DialogFooter::new()
                .child(
                    Button::new("skip-app-update")
                        .ghost()
                        .cursor_pointer()
                        .label(SharedString::from(t!("update.skip")))
                        .on_click(cx.listener(|this, _, window, cx| this.skip(window, cx))),
                )
                .child(
                    Button::new("release-page-app-update")
                        .ghost()
                        .cursor_pointer()
                        .label(SharedString::from(t!("update.open_release")))
                        .on_click(cx.listener(|this, _, window, cx| this.open_release_page(window, cx))),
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
                        .track_focus(&self.primary)
                        .label(SharedString::from(t!("update.download_in_app")))
                        .on_click(cx.listener(|this, _, _, cx| this.start_download(cx))),
                )
        } else {
            DialogFooter::new()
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
                        .track_focus(&self.primary)
                        .label(SharedString::from(t!("update.download")))
                        .on_click(cx.listener(|this, _, window, cx| this.open_release_page(window, cx))),
                )
        };

        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(theme.muted_foreground).child(SharedString::from(versions)))
            .child(notes)
            .when(update.service_protocol_changed() && service_installed(cx), |this| {
                this.child(div().text_sm().text_color(theme.warning).child(SharedString::from(t!("update.service"))))
            })
            .when_some(status_bar, |this, bar| this.child(bar))
            .child(footer)
    }
}
