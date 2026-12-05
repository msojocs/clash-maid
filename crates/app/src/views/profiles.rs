//! 订阅页：导入、切换、更新、删除订阅，编辑订阅和增强项文件（docs/06-ui.md §4）。
//! 本地文件可以从文件对话框选择，也可以拖到页面上；订阅卡片可以拖动排序，右键打开菜单。

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use cm_config::Uid;
use cm_config::enhance::ChainLog;
use cm_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT, ProfileItem, ProfileKind};
use cm_core::profiles::download::Strategy;
use cm_core::profiles::{ImportOptions, TaskStatus};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::animation::ease_out_cubic;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity,
    ExternalPaths, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, pulsating_between,
};
use rust_i18n::t;

use super::common::{opens_dialog, spinner};
use super::seq_editor::DragPreview;
use super::{profile_editor, profile_info, seq_editor};
use crate::app::{self, notify};
use crate::fmt;

/// 拖动中的订阅卡片
#[derive(Clone)]
struct DraggedProfile {
    uid: Uid,
    name: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportKind {
    Url,
    Files,
}

pub struct ProfilesPage {
    url: Entity<InputState>,
    /// 正在进行的导入（链接或文件），完成前对应按钮显示加载状态
    importing: Option<(ImportKind, Task<()>)>,
    /// 正在进行的“更新全部”任务；单独更新某一个订阅时不计入
    updating_all: Option<Task<()>>,
    creating: bool,
    /// 记录当前激活订阅的变化轮次，用于触发切换完成后的高亮过渡动画
    last_current: Option<Uid>,
    activated_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl ProfilesPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url = cx.new(|cx| InputState::new(window, cx).placeholder(t!("profiles.url_placeholder").into_owned()));
        let models = app::models(cx).clone();
        let initial_current = models.profiles.read(cx).get().current.clone();
        let subscriptions = vec![
            cx.observe(&models.profiles, |this, profiles, cx| {
                let current = profiles.read(cx).get().current.clone();
                if current != this.last_current {
                    this.last_current = current;
                    this.activated_epoch = this.activated_epoch.wrapping_add(1);
                }
                cx.notify();
            }),
            cx.observe(&models.profile_status, |_, _, cx| cx.notify()),
            cx.observe(&models.switching_profile, |_, _, cx| cx.notify()),
            cx.observe(&models.runtime, |_, _, cx| cx.notify()),
            cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.import(window, cx);
                }
            }),
        ];
        Self {
            url,
            importing: None,
            updating_all: None,
            creating: false,
            last_current: initial_current,
            activated_epoch: 0,
            _subscriptions: subscriptions,
        }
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
        self.importing = Some((
            ImportKind::Url,
            cx.spawn(async move |this, cx| {
                task.await;
                let _ = this.update(cx, |this, cx| {
                    this.importing = None;
                    cx.notify();
                });
            }),
        ));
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
        self.importing = Some((
            ImportKind::Files,
            cx.spawn(async move |this, cx| {
                futures::future::join_all(tasks).await;
                let _ = this.update(cx, |this, cx| {
                    this.importing = None;
                    cx.notify();
                });
            }),
        ));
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

    fn update_all(&mut self, cx: &mut Context<Self>) {
        if self.updating_all.is_some() {
            return;
        }
        let task = app::update_all_profiles(cx);
        self.updating_all = Some(cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |this, cx| {
                this.updating_all = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let importing_kind = self.importing.as_ref().map(|(kind, _)| *kind);
        let importing = importing_kind.is_some();
        let updating_all = self.updating_all.is_some();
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
                                .cursor_pointer()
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
                    .loading(importing_kind == Some(ImportKind::Url))
                    .disabled(importing)
                    .when(!importing, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
            )
            .child(
                Button::new("import-file")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::FileUp))
                    .label(SharedString::from(t!("profiles.import_file")))
                    .loading(importing_kind == Some(ImportKind::Files))
                    .disabled(importing)
                    .when(!importing, |this| this.cursor_pointer())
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
                    .when(!self.creating, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.create_local(cx))),
            )
            .child(
                Button::new("update-all")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::RefreshCw))
                    .loading_icon(Icon::from(Lucide::RefreshCw))
                    .label(SharedString::from(t!("profiles.update_all")))
                    .loading(updating_all)
                    .disabled(updating_all)
                    .when(!updating_all, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.update_all(cx))),
            )
    }
}

impl Render for ProfilesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let models = app::models(cx);
        let profiles = models.profiles.read(cx).get().clone();
        let status = models.profile_status.read(cx).get().clone();
        let switching = models.switching_profile.read(cx).clone();
        let items: Vec<&ProfileItem> = profiles.items.iter().filter(|p| p.kind.is_profile()).collect();

        let now = SystemTime::now();
        let profiles_block = if items.is_empty() {
            div()
                .py_8()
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
            let cards: Vec<AnyElement> = items
                .iter()
                .enumerate()
                .map(|(ix, item)| {
                    let current = profiles.current.as_ref() == Some(&item.uid);
                    render_card(
                        ix,
                        item,
                        current,
                        switching.as_ref(),
                        self.activated_epoch,
                        status.get(&item.uid),
                        now,
                        cx,
                    )
                    .into_any_element()
                })
                .collect();
            div().grid().grid_cols(2).gap_3().children(cards).into_any_element()
        };
        let globals: Vec<AnyElement> = [GLOBAL_MERGE, GLOBAL_SCRIPT]
            .iter()
            .enumerate()
            .filter_map(|(ix, uid)| Some(render_global(ix, profiles.find(uid)?, cx).into_any_element()))
            .collect();
        let body = div().id("profiles").size_full().p_4().overflow_y_scrollbar().child(
            v_flex().gap_4().child(profiles_block).when(!globals.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(div().font_semibold().child(SharedString::from(t!("profiles.globals"))))
                                .child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(SharedString::from(t!("profiles.globals_desc"))),
                                ),
                        )
                        .child(div().grid().grid_cols(2).gap_3().children(globals)),
                )
            }),
        );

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

#[allow(clippy::too_many_arguments)]
fn render_card(
    ix: usize,
    item: &ProfileItem,
    current: bool,
    switching: Option<&Uid>,
    activated_epoch: u64,
    status: Option<&TaskStatus>,
    now: SystemTime,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let remote = item.kind == ProfileKind::Remote;
    let running = status.is_some_and(|s| s.running);
    let error = status.and_then(|s| s.last_error.as_ref());
    let uid = item.uid.clone();
    let any_switching = switching.is_some();
    let is_switching_target = switching == Some(&uid);
    let clickable = !current && !any_switching;
    let source = if remote {
        item.url.as_deref().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_owned))
    } else {
        item.desc.clone()
    };

    let title = h_flex()
        .gap_2()
        .child(div().flex_1().min_w_0().truncate().font_semibold().child(item.name.clone()))
        .when(is_switching_target, |this| {
            this.child(
                h_flex()
                    .gap_1()
                    .child(spinner().xsmall().color(theme.primary))
                    .child(Tag::primary().small().outline().child(SharedString::from(t!("profiles.switching")))),
            )
        })
        .when(current && !is_switching_target, |this| {
            this.child(Tag::primary().small().child(SharedString::from(t!("profiles.current"))))
        })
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
        spinner().xsmall().into_any_element()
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

    // 当前订阅的增强项在运行时配置里有日志
    let logs = if current {
        let uids: Vec<Uid> = item.option.chain().map(|(_, uid)| uid.clone()).collect();
        profile_editor::chain_logs(&uids, cx)
    } else {
        Vec::new()
    };
    let actions = h_flex()
        .gap_1()
        .when(!logs.is_empty(), |this| {
            let title: SharedString = t!("profiles.logs_title", name = item.name).into();
            this.child(logs_button(("logs", ix), title, logs, cx))
        })
        .when(remote, |this| {
            let uid = uid.clone();
            this.child(
                Button::new(("update", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::RefreshCw))
                    .loading_icon(Icon::from(Lucide::RefreshCw))
                    .tooltip(SharedString::from(t!("profiles.update")))
                    .loading(running)
                    .disabled(running)
                    .when(!running, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| app::update_profile(uid.clone(), cx)),
            )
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
                .when(!(current || running), |this| this.cursor_pointer())
                .on_click(move |_, window, cx| confirm_delete(uid.clone(), name.clone(), window, cx))
        })
        .child(profile_menu(ix, item));

    let dragged = DraggedProfile { uid: uid.clone(), name: item.name.clone().into() };
    let primary = theme.primary;
    let card = v_flex()
        .id(("profile", ix))
        .p_3()
        .gap_2()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(if current || is_switching_target { primary } else { theme.border })
        .when(current && !is_switching_target, |this| this.bg(primary.opacity(0.06)))
        .when(any_switching && !is_switching_target, |this| this.opacity(0.6))
        .when(clickable, |this| {
            let uid = uid.clone();
            this.cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .on_click(move |_, _, cx| app::use_profile(uid.clone(), cx))
        })
        .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| DragPreview(dragged.name.clone())))
        .drag_over::<DraggedProfile>(|style, _, _, cx| style.bg(cx.theme().drop_target))
        .on_drop({
            let uid = uid.clone();
            move |dragged: &DraggedProfile, _, cx| drop_profile(&dragged.uid, &uid, cx)
        })
        .child(title)
        .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(source.unwrap_or_default()))
        .when_some(usage, |this, usage| this.child(div().text_xs().text_color(theme.muted_foreground).child(usage)))
        .child(
            h_flex()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(state)
                // 按钮的点击不算点击卡片
                .child(div().id(("actions", ix)).on_click(|_, _, cx| cx.stop_propagation()).child(actions)),
        )
        .context_menu(card_menu(item, current, any_switching, running));

    if is_switching_target {
        card.with_animation(
            ElementId::NamedInteger("profile-switching".into(), ix as u64),
            Animation::new(Duration::from_millis(900)).repeat().with_easing(pulsating_between(0.35, 1.0)),
            move |this, delta| this.border_color(primary.opacity(delta)).bg(primary.opacity(0.03 + 0.08 * delta)),
        )
        .into_any_element()
    } else if current && activated_epoch > 0 {
        card.with_animation(
            ElementId::NamedInteger("profile-activated".into(), activated_epoch),
            Animation::new(Duration::from_millis(280)).with_easing(ease_out_cubic),
            move |this, delta| this.bg(primary.opacity(0.18 - 0.12 * delta)),
        )
        .into_any_element()
    } else {
        card.into_any_element()
    }
}

/// 卡片的右键菜单
fn card_menu(
    item: &ProfileItem,
    current: bool,
    any_switching: bool,
    running: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    let (uid, name, file) = (item.uid.clone(), item.name.clone(), item.file.clone());
    let remote = item.kind == ProfileKind::Remote;
    let url = item.url.clone().filter(|_| remote);
    // 订阅响应头给出的网址，只打开 http(s)
    let home = item.home.clone().filter(|home| profile_info::is_http_url(home));
    move |menu, _, cx| {
        let core_running = app::models(cx).run.read(cx).get().core.is_running();
        let uid = uid.clone();
        let mut menu = menu
            .item(menu_item(t!("profiles.use"), Lucide::Check).disabled(current || any_switching).on_click({
                let uid = uid.clone();
                move |_, _, cx| app::use_profile(uid.clone(), cx)
            }))
            .separator()
            .item(menu_item(t!("profiles.edit_info"), Lucide::Pencil).on_click({
                let uid = uid.clone();
                opens_dialog(move |window, cx| profile_info::open(uid.clone(), window, cx))
            }))
            .item(menu_item(t!("profiles.edit_file"), Lucide::FilePen).on_click({
                let uid = uid.clone();
                opens_dialog(move |window, cx| profile_editor::edit_file(uid.clone(), window, cx))
            }))
            .item(menu_item(t!("profiles.reveal"), Lucide::FolderOpen).on_click({
                let file = file.clone();
                move |_, _, cx| cx.reveal_path(&app::core(cx).paths().profile_file(&file))
            }));
        if remote {
            menu = menu
                .separator()
                .item(menu_item(t!("profiles.update"), Lucide::RefreshCw).disabled(running).on_click({
                    let uid = uid.clone();
                    move |_, _, cx| app::update_profile(uid.clone(), cx)
                }))
                .item(
                    menu_item(t!("profiles.update_via_core"), Lucide::RefreshCw)
                        .disabled(running || !core_running)
                        .on_click({
                            let uid = uid.clone();
                            move |_, _, cx| app::update_profile_via(uid.clone(), Some(Strategy::CoreProxy), cx)
                        }),
                );
        }
        if let Some(url) = url.clone() {
            menu = menu.item(menu_item(t!("profiles.copy_link"), Lucide::Copy).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                notify::success(t!("profiles.link_copied"), cx);
            }));
        }
        if let Some(home) = home.clone() {
            menu = menu
                .item(menu_item(t!("profiles.open_home"), Lucide::Globe).on_click(move |_, _, cx| cx.open_url(&home)));
        }
        let name = name.clone();
        menu.separator().item(
            menu_item(t!("profiles.delete"), Lucide::Trash)
                .danger()
                // 当前订阅不能删除
                .disabled(current || running)
                .on_click(opens_dialog(move |window, cx| confirm_delete(uid.clone(), name.clone(), window, cx))),
        )
    }
}

fn menu_item(label: std::borrow::Cow<'static, str>, icon: Lucide) -> PopupMenuItem {
    PopupMenuItem::new(SharedString::from(label)).icon(Icon::from(icon))
}

/// 把拖动的订阅放到目标的位置
fn drop_profile(from: &Uid, to: &Uid, cx: &mut App) {
    let core = app::core(cx);
    let profiles = core.profiles().get();
    let uids: Vec<Uid> = profiles.items.iter().filter(|p| p.kind.is_profile()).map(|p| p.uid.clone()).collect();
    let Some(order) = moved(&uids, from, to) else {
        return;
    };
    let task = core.profiles().reorder(order);
    cx.spawn(async move |cx| {
        if let Err(e) = task.await {
            cx.update(|cx| notify::core_error(&e, cx));
        }
    })
    .detach();
}

/// 把 `from` 移到 `to` 所在的位置；没有变化时返回 None
fn moved(uids: &[Uid], from: &Uid, to: &Uid) -> Option<Vec<Uid>> {
    let from = uids.iter().position(|uid| uid == from)?;
    let to = uids.iter().position(|uid| uid == to)?;
    if from == to {
        return None;
    }
    let mut order = uids.to_vec();
    let uid = order.remove(from);
    order.insert(to, uid);
    Some(order)
}

/// 编辑订阅文件和绑定的增强项，打开文件
fn profile_menu(ix: usize, item: &ProfileItem) -> impl IntoElement {
    let uid = item.uid.clone();
    let file = item.file.clone();
    let chain: Vec<(SharedString, Lucide, ProfileKind, Uid)> = item
        .option
        .chain()
        .filter_map(|(kind, uid)| {
            let label = profile_editor::enhancement_label(&kind, uid)?;
            Some((label, profile_editor::enhancement_icon(&kind), kind, uid.clone()))
        })
        .collect();
    Button::new(("profile-menu", ix))
        .xsmall()
        .ghost()
        .cursor_pointer()
        .icon(Icon::from(Lucide::EllipsisVertical))
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
            let mut menu = menu
                .item(menu_item(t!("profiles.edit_info"), Lucide::Pencil).on_click({
                    let uid = uid.clone();
                    opens_dialog(move |window, cx| profile_info::open(uid.clone(), window, cx))
                }))
                .item(menu_item(t!("profiles.edit_file"), Lucide::FilePen).on_click({
                    let uid = uid.clone();
                    opens_dialog(move |window, cx| profile_editor::edit_file(uid.clone(), window, cx))
                }));
            if !chain.is_empty() {
                menu = menu.separator().label(SharedString::from(t!("profiles.enhancements")));
            }
            for (label, icon, kind, uid) in chain.iter().cloned() {
                menu = menu.item(PopupMenuItem::new(label).icon(Icon::from(icon)).on_click(opens_dialog(
                    move |window, cx| {
                        // 规则、节点和代理组有可视化编辑，里面可以切换到文本
                        if seq_editor::supports(&kind) {
                            seq_editor::open(uid.clone(), window, cx);
                        } else {
                            profile_editor::edit_file(uid.clone(), window, cx);
                        }
                    },
                )));
            }
            let file = file.clone();
            menu.separator().item(
                PopupMenuItem::new(SharedString::from(t!("profiles.open_file")))
                    .icon(Icon::from(Lucide::FolderOpen))
                    .on_click(move |_, _, cx| open_file(&file, cx)),
            )
        })
}

/// 全局扩展配置和脚本：点击卡片编辑
fn render_global(ix: usize, item: &ProfileItem, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let label = profile_editor::enhancement_label(&item.kind, &item.uid).unwrap_or_else(|| item.name.clone().into());
    let desc = if item.kind == ProfileKind::Script {
        t!("profiles.global_script_desc")
    } else {
        t!("profiles.global_merge_desc")
    };
    let logs = profile_editor::chain_logs(std::slice::from_ref(&item.uid), cx);
    let (uid, file) = (item.uid.clone(), item.file.clone());
    h_flex()
        .id(("global", ix))
        .p_3()
        .gap_3()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|style| style.bg(theme.list_hover))
        .on_click(move |_, window, cx| profile_editor::edit_file(uid.clone(), window, cx))
        .child(Icon::from(profile_editor::enhancement_icon(&item.kind)).text_color(theme.muted_foreground))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().truncate().font_semibold().child(label.clone()))
                .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(SharedString::from(desc))),
        )
        .child(
            h_flex()
                .id(("global-actions", ix))
                .gap_1()
                .on_click(|_, _, cx| cx.stop_propagation())
                .when(!logs.is_empty(), |this| this.child(logs_button(("global-logs", ix), label, logs, cx)))
                .child(
                    Button::new(("global-open", ix))
                        .xsmall()
                        .ghost()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::FolderOpen))
                        .tooltip(SharedString::from(t!("profiles.open_file")))
                        .on_click(move |_, _, cx| open_file(&file, cx)),
                ),
        )
}

/// 颜色取最严重的一条日志
fn logs_button(
    id: impl Into<ElementId>,
    title: SharedString,
    logs: Vec<(Uid, Vec<ChainLog>)>,
    cx: &App,
) -> impl IntoElement {
    let color = profile_editor::logs_color(&logs, cx);
    Button::new(id)
        .xsmall()
        .ghost()
        .cursor_pointer()
        .icon(Icon::from(Lucide::ScrollText).text_color(color))
        .tooltip(SharedString::from(t!("profiles.logs")))
        .on_click(move |_, window, cx| profile_editor::show_logs(title.clone(), logs.clone(), window, cx))
}

fn open_file(file: &str, cx: &mut App) {
    let path = app::core(cx).paths().profile_file(file);
    cx.open_with_system(&path);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_profiles() {
        let uids: Vec<Uid> = ["a", "b", "c"].into_iter().map(Uid::from).collect();
        let order = |from: &str, to: &str| {
            moved(&uids, &from.into(), &to.into()).map(|order| order.iter().map(|u| u.to_string()).collect::<String>())
        };
        assert_eq!(order("a", "c").as_deref(), Some("bca"));
        assert_eq!(order("c", "a").as_deref(), Some("cab"));
        assert_eq!(order("b", "a").as_deref(), Some("bac"));
        assert_eq!(order("b", "b"), None);
        assert_eq!(order("x", "a"), None);
    }
}
