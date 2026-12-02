//! 订阅页：导入、切换、更新、删除订阅（docs/06-ui.md §4.3）。
//! 本地文件可以从文件对话框选择，也可以拖到页面上。

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use cg_config::Uid;
use cg_config::profile::{ProfileItem, ProfileKind};
use cg_core::profiles::{ImportOptions, TaskStatus};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, ExternalPaths, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div,
};
use rust_i18n::t;

use crate::app::{self, notify};
use crate::fmt;

pub struct ProfilesPage {
    url: Entity<InputState>,
    /// 正在进行的导入（链接或文件），完成前导入按钮显示加载状态
    importing: Option<Task<()>>,
    creating: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProfilesPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url = cx.new(|cx| InputState::new(window, cx).placeholder(t!("profiles.url_placeholder").into_owned()));
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.profiles, |_, _, cx| cx.notify()),
            cx.observe(&models.profile_status, |_, _, cx| cx.notify()),
            cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.import(window, cx);
                }
            }),
        ];
        Self { url, importing: None, creating: false, _subscriptions: subscriptions }
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.importing.is_some() {
            return;
        }
        let url = self.url.read(cx).value().trim().to_owned();
        if url.is_empty() {
            return;
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            notify::warning(t!("profiles.invalid_url"), cx);
            return;
        }
        self.url.update(cx, |input, cx| input.clean(window, cx));
        let task = app::import_url(url, None, cx);
        self.importing = Some(cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |this, cx| {
                this.importing = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 只在用户点击时读取剪贴板
    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.url.update(cx, |input, cx| {
            input.set_value(text.trim().to_owned(), window, cx);
            input.focus(window, cx);
        });
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t!("profiles.import").into()),
        });
        cx.spawn(async move |this, cx| match picked.await {
            Ok(Ok(Some(paths))) => {
                let _ = this.update(cx, |this, cx| this.import_files(paths, cx));
            }
            // Linux 上没有可用的文件选择门户时会失败
            Ok(Err(e)) => {
                tracing::warn!("file dialog failed: {e:#}");
                cx.update(|cx| notify::warning(t!("profiles.file_dialog_failed"), cx));
            }
            _ => {}
        })
        .detach();
    }

    fn import_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.importing.is_some() || paths.is_empty() {
            return;
        }
        let tasks: Vec<Task<()>> = paths.into_iter().map(|path| app::import_file(path, cx)).collect();
        self.importing = Some(cx.spawn(async move |this, cx| {
            futures::future::join_all(tasks).await;
            let _ = this.update(cx, |this, cx| {
                this.importing = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn create_local(&mut self, cx: &mut Context<Self>) {
        if self.creating {
            return;
        }
        self.creating = true;
        cx.notify();
        let options = ImportOptions { name: Some(t!("profiles.local_name").into_owned()), ..Default::default() };
        let task = app::core(cx).profiles().create_local(options);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.creating = false;
                cx.notify();
                if let Err(e) = result {
                    notify::core_error(&e, cx);
                }
            });
        })
        .detach();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let importing = self.importing.is_some();
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.url)
                        .small()
                        .prefix(Icon::from(Lucide::Link).small())
                        .suffix(
                            Button::new("paste")
                                .xsmall()
                                .ghost()
                                .icon(Icon::from(Lucide::ClipboardPaste))
                                .tooltip(SharedString::from(t!("profiles.paste")))
                                .on_click(cx.listener(|this, _, window, cx| this.paste(window, cx))),
                        )
                        .cleanable(true),
                ),
            )
            .child(
                Button::new("import")
                    .small()
                    .primary()
                    .icon(Icon::from(Lucide::Download))
                    .label(SharedString::from(t!("profiles.import")))
                    .loading(importing)
                    .disabled(importing)
                    .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
            )
            .child(
                Button::new("import-file")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::FileUp))
                    .label(SharedString::from(t!("profiles.import_file")))
                    .disabled(importing)
                    .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
            )
            .child(
                Button::new("new-local")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::Plus))
                    .label(SharedString::from(t!("profiles.new_local")))
                    .loading(self.creating)
                    .disabled(self.creating)
                    .on_click(cx.listener(|this, _, _, cx| this.create_local(cx))),
            )
            .child(
                Button::new("update-all")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::RefreshCw))
                    .label(SharedString::from(t!("profiles.update_all")))
                    .on_click(|_, _, cx| app::update_all_profiles(cx)),
            )
    }
}

impl Render for ProfilesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let models = app::models(cx);
        let profiles = models.profiles.read(cx).get().clone();
        let status = models.profile_status.read(cx).get().clone();
        let items: Vec<&ProfileItem> = profiles.items.iter().filter(|p| p.kind.is_profile()).collect();

        let body = if items.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::from(Lucide::FileText)),
                            )
                            .title(EmptyTitle::new().child(SharedString::from(t!("profiles.empty"))))
                            .description(EmptyDescription::new().child(SharedString::from(t!("profiles.empty_desc")))),
                    ),
                )
                .into_any_element()
        } else {
            let now = SystemTime::now();
            let cards: Vec<AnyElement> = items
                .iter()
                .enumerate()
                .map(|(ix, item)| {
                    let current = profiles.current.as_ref() == Some(&item.uid);
                    render_card(ix, item, current, status.get(&item.uid), now, cx).into_any_element()
                })
                .collect();
            div()
                .id("profiles")
                .size_full()
                .p_4()
                .overflow_y_scrollbar()
                .child(div().grid().grid_cols(2).gap_3().children(cards))
                .into_any_element()
        };

        v_flex()
            .id("profiles-page")
            .size_full()
            .child(self.render_header(cx))
            .child(div().flex_1().min_h_0().child(body))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let paths = paths.paths().iter().filter(|p| is_yaml(p)).cloned().collect::<Vec<_>>();
                if paths.is_empty() {
                    notify::warning(t!("profiles.drop_yaml_only"), cx);
                }
                this.import_files(paths, cx);
            }))
    }
}

fn render_card(
    ix: usize,
    item: &ProfileItem,
    current: bool,
    status: Option<&TaskStatus>,
    now: SystemTime,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let remote = item.kind == ProfileKind::Remote;
    let running = status.is_some_and(|s| s.running);
    let error = status.and_then(|s| s.last_error.as_ref());
    let uid = item.uid.clone();
    let source = if remote {
        item.url.as_deref().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_owned))
    } else {
        item.desc.clone()
    };

    let title = h_flex()
        .gap_2()
        .child(div().flex_1().min_w_0().truncate().font_semibold().child(item.name.clone()))
        .when(current, |this| this.child(Tag::primary().small().child(SharedString::from(t!("profiles.current")))))
        .child(Tag::secondary().small().outline().child(SharedString::from(if remote {
            t!("profiles.remote")
        } else {
            t!("profiles.local")
        })));

    let usage = item.extra.as_ref().filter(|u| u.total > 0 || u.expire > 0).map(|usage| {
        let percent = if usage.total > 0 { usage.used() as f32 / usage.total as f32 * 100.0 } else { 0.0 };
        v_flex()
            .gap_1()
            .when(usage.total > 0, |this| {
                this.child(Progress::new(("usage", ix)).xsmall().value(percent)).child(SharedString::from(t!(
                    "profiles.usage",
                    used = fmt::bytes(usage.used()),
                    total = fmt::bytes(usage.total)
                )))
            })
            .when(usage.expire > 0, |this| {
                this.child(SharedString::from(t!("profiles.expires", date = fmt::date(usage.expire))))
            })
    });

    let state: AnyElement = if running {
        Spinner::new().xsmall().into_any_element()
    } else if let Some(error) = error {
        let detail = format!("{}: {}", notify::error_title(error), error.detail);
        div()
            .id(("error", ix))
            .min_w_0()
            .truncate()
            .text_color(theme.danger)
            .child(detail.clone())
            .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
            .into_any_element()
    } else if let Some(updated) = item.updated {
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(updated);
        div().child(SharedString::from(t!("profiles.updated_ago", ago = fmt::ago(then, now)))).into_any_element()
    } else {
        div().into_any_element()
    };

    let actions = h_flex()
        .gap_1()
        .when(remote, |this| {
            let uid = uid.clone();
            this.child(
                Button::new(("update", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::RefreshCw))
                    .tooltip(SharedString::from(t!("profiles.update")))
                    .disabled(running)
                    .on_click(move |_, _, cx| app::update_profile(uid.clone(), cx)),
            )
        })
        .child({
            let file = item.file.clone();
            Button::new(("open", ix))
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::FolderOpen))
                .tooltip(SharedString::from(t!("profiles.open_file")))
                .on_click(move |_, _, cx| {
                    let path = app::core(cx).paths().profile_file(&file);
                    cx.open_with_system(&path);
                })
        })
        .child({
            let (uid, name) = (uid.clone(), item.name.clone());
            Button::new(("delete", ix))
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::Trash))
                .tooltip(SharedString::from(t!("profiles.delete")))
                // 当前订阅不能删除
                .disabled(current || running)
                .on_click(move |_, window, cx| confirm_delete(uid.clone(), name.clone(), window, cx))
        });

    v_flex()
        .id(("profile", ix))
        .p_3()
        .gap_2()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(if current { theme.primary } else { theme.border })
        .when(current, |this| this.bg(theme.primary.opacity(0.06)))
        .when(!current, |this| {
            let uid = uid.clone();
            this.cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .on_click(move |_, _, cx| app::use_profile(uid.clone(), cx))
        })
        .child(title)
        .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(source.unwrap_or_default()))
        .when_some(usage, |this, usage| this.child(div().text_xs().text_color(theme.muted_foreground).child(usage)))
        .child(h_flex().justify_between().text_xs().text_color(theme.muted_foreground).child(state).child(actions))
}

fn is_yaml(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"))
}

fn confirm_delete(uid: Uid, name: String, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let uid = uid.clone();
        dialog
            .title(t!("profiles.delete_title").into_owned())
            .description(t!("profiles.delete_desc", name = name).into_owned())
            .show_cancel(true)
            .ok_text(t!("common.delete").into_owned())
            .ok_variant(ButtonVariant::Danger)
            .on_ok(move |_, _, cx| {
                let task = app::core(cx).profiles().delete(uid.clone());
                cx.spawn(async move |cx| {
                    if let Err(e) = task.await {
                        cx.update(|cx| notify::core_error(&e, cx));
                    }
                })
                .detach();
                true
            })
    });
}
