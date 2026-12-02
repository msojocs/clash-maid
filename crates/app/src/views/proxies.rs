//! 代理页：出站模式、代理组和节点、测速（docs/06-ui.md §4.2）

use std::collections::HashSet;
use std::sync::Arc;

use cg_core::core::manager::CoreState;
use cg_core::proxies::{DelayMap, DelayState, GroupView, Member, test_url};
use cg_mihomo::TunnelMode;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
};
use rust_i18n::t;

use crate::app::{self, notify};
use crate::fmt::{self, DelayGrade};
use crate::models;

/// 自动列数时每张节点卡片的最小宽度
const NODE_MIN_WIDTH: f32 = 200.0;
/// 侧栏展开、收起时的宽度，用来估算内容区宽度
const SIDEBAR_WIDTH: (f32, f32) = (255.0, 48.0);

pub struct ProxiesPage {
    /// 页面可见期间持有，让代理列表定时刷新
    fresh: Option<cg_core::streams::Subscription<()>>,
    /// 收起的组
    collapsed: HashSet<String>,
    /// 正在进行的“全部测速”；drop 时取消
    testing_all: Option<Task<()>>,
    starting: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProxiesPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.proxies, |_, _, cx| cx.notify()),
            cx.observe(&models.delays, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.base, |_, _, cx| cx.notify()),
            cx.observe(&models.settings, |_, _, cx| cx.notify()),
        ];
        Self {
            fresh: None,
            collapsed: HashSet::new(),
            testing_all: None,
            starting: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if visible == self.fresh.is_some() {
            return;
        }
        self.fresh = visible.then(|| app::core(cx).proxies().keep_fresh());
    }

    fn start_core(&mut self, cx: &mut Context<Self>) {
        if self.starting {
            return;
        }
        self.starting = true;
        cx.notify();
        let task = app::core(cx).start_core();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.starting = false;
                cx.notify();
                if let Err(e) = result {
                    notify::core_error(&e, cx);
                }
            });
        })
        .detach();
    }

    fn test_all(&mut self, cx: &mut Context<Self>) {
        if self.testing_all.is_some() {
            return;
        }
        let task = app::core(cx).proxies().test_all();
        self.testing_all = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.testing_all = None;
                cx.notify();
                if let Err(e) = result {
                    notify::core_error(&e, cx);
                }
            });
        }));
        cx.notify();
    }

    fn toggle_group(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(name) {
            self.collapsed.insert(name.to_owned());
        }
        cx.notify();
    }

    fn render_header(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let base = models::base(cx);
        let mode = base.mode().to_owned();
        let modes = [TunnelMode::Rule, TunnelMode::Global, TunnelMode::Direct];
        let buttons = modes.iter().map(|m| {
            Button::new(m.as_str())
                .label(SharedString::from(t!(format!("mode.{}", m.as_str()))))
                .selected(mode == m.as_str())
        });
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(ButtonGroup::new("mode").outline().compact().small().children(buttons).on_click(
                move |selected: &Vec<usize>, _, cx| {
                    if let Some(&ix) = selected.first() {
                        app::set_mode(modes[ix], cx);
                    }
                },
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("test-all")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Zap))
                            .label(SharedString::from(t!("proxies.test_all")))
                            .loading(self.testing_all.is_some())
                            .disabled(!running || self.testing_all.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.test_all(cx))),
                    )
                    .child(
                        Button::new("refresh")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::RefreshCw))
                            .tooltip(SharedString::from(t!("common.refresh")))
                            .disabled(!running)
                            .on_click(|_, _, cx| app::core(cx).proxies().refresh().detach()),
                    ),
            )
    }

    /// 内核没有运行时的提示和启动按钮
    fn render_not_running(&self, core: &CoreState, cx: &mut Context<Self>) -> impl IntoElement {
        let detail = match core {
            CoreState::Failed { error, .. } | CoreState::Crashed { error, .. } => {
                format!("{}: {}", notify::error_title(error), error.detail)
            }
            _ => t!("core.not_running_desc").into_owned(),
        };
        let busy = self.starting || matches!(core, CoreState::Starting { .. } | CoreState::Stopping);
        centered(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(icon_media(Lucide::Cpu))
                        .title(EmptyTitle::new().child(SharedString::from(t!("core.not_running"))))
                        .description(EmptyDescription::new().child(detail)),
                )
                .content(
                    EmptyContent::new().child(
                        Button::new("start-core")
                            .primary()
                            .icon(Icon::from(Lucide::Play))
                            .label(SharedString::from(t!("core.start")))
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.start_core(cx))),
                    ),
                ),
        )
    }

    fn render_group(
        &self,
        ix: usize,
        group: &Arc<GroupView>,
        columns: u16,
        delays: &DelayMap,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = models::settings(cx);
        let url = test_url(None, Some(&group.group), &settings.latency);
        let name = group.name().to_owned();
        let collapsed = self.collapsed.contains(&name);
        let testing = group.members.iter().any(|m| delays.is_testing(m.name(), &url));
        let theme = cx.theme();
        let header = h_flex()
            .id(("group-header", ix))
            .px_3()
            .py_2()
            .gap_2()
            .cursor_pointer()
            .child(Icon::from(if collapsed { Lucide::ChevronRight } else { Lucide::ChevronDown }).small())
            .child(div().font_semibold().child(name.clone()))
            .child(Tag::secondary().small().child(group.group.kind.as_str().to_owned()))
            .when_some(group.group.now.clone(), |this, now| {
                this.child(div().min_w_0().truncate().text_sm().text_color(theme.muted_foreground).child(now))
            })
            .when(group.group.fixed.as_deref().is_some_and(|f| !f.is_empty()), |this| {
                let group_name = name.clone();
                this.child(Tag::info().small().child(SharedString::from(t!("proxies.fixed")))).child(
                    Button::new(("unfix", ix))
                        .xsmall()
                        .ghost()
                        .label(SharedString::from(t!("proxies.unfix")))
                        .on_click(move |_, _, cx| unfix(&group_name, cx)),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(t!("proxies.nodes", n = group.members.len()))),
            )
            .child({
                let group_name = name.clone();
                Button::new(("test-group", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::Zap))
                    .tooltip(SharedString::from(t!("proxies.test_group")))
                    .loading(testing)
                    .disabled(testing)
                    .on_click(move |_, _, cx| app::core(cx).proxies().test_group(&group_name, None).detach())
            })
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&name, cx)));

        v_flex().id(("group", ix)).border_1().border_color(theme.border).rounded(theme.radius_lg).child(header).when(
            !collapsed,
            |this| {
                let nodes: Vec<AnyElement> = group
                    .members
                    .iter()
                    .enumerate()
                    .map(|(i, member)| render_node(i, group, member, &url, delays, cx).into_any_element())
                    .collect();
                this.child(div().grid().grid_cols(columns).gap_2().px_3().pb_3().children(nodes))
            },
        )
    }

    fn columns(&self, window: &Window, cx: &App) -> u16 {
        let ui = &models::settings(cx).ui;
        if ui.proxy_columns > 0 {
            return u16::from(ui.proxy_columns);
        }
        let sidebar = if ui.sidebar_collapsed { SIDEBAR_WIDTH.1 } else { SIDEBAR_WIDTH.0 };
        let width: f32 = window.viewport_size().width.into();
        // 两边的内边距和卡片的边框
        let content = (width - sidebar - 64.0).max(NODE_MIN_WIDTH);
        ((content / NODE_MIN_WIDTH) as u16).clamp(1, 6)
    }
}

impl Render for ProxiesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let models = app::models(cx);
        let run = models.run.read(cx).get().clone();
        let view = models.proxies.read(cx).get().clone();
        let delays = models.delays.read(cx).get().clone();
        let running = run.core.is_running();

        let body = if !running {
            self.render_not_running(&run.core, cx).into_any_element()
        } else if view.mode == TunnelMode::Direct {
            centered(
                Empty::new().header(
                    EmptyHeader::new()
                        .media(icon_media(Lucide::ArrowRight))
                        .title(EmptyTitle::new().child(SharedString::from(t!("mode.direct"))))
                        .description(EmptyDescription::new().child(SharedString::from(t!("proxies.direct")))),
                ),
            )
            .into_any_element()
        } else {
            let groups: Vec<_> = view.visible_groups().cloned().collect();
            if groups.is_empty() {
                centered(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(icon_media(Lucide::Inbox))
                            .title(EmptyTitle::new().child(SharedString::from(t!("proxies.empty")))),
                    ),
                )
                .into_any_element()
            } else {
                let columns = self.columns(window, cx);
                let cards: Vec<AnyElement> = groups
                    .iter()
                    .enumerate()
                    .map(|(ix, group)| self.render_group(ix, group, columns, &delays, cx).into_any_element())
                    .collect();
                v_flex()
                    .id("groups")
                    .size_full()
                    .p_4()
                    .gap_3()
                    .overflow_y_scrollbar()
                    .children(cards)
                    .into_any_element()
            }
        };

        v_flex().size_full().child(self.render_header(running, cx)).child(div().flex_1().min_h_0().child(body))
    }
}

fn render_node(
    ix: usize,
    group: &Arc<GroupView>,
    member: &Member,
    url: &str,
    delays: &DelayMap,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let name = member.name().to_owned();
    let selected = group.group.now.as_deref() == Some(name.as_str());
    let selectable = group.group.kind.is_selectable() && !selected;
    let kind = match member {
        Member::Group(p) | Member::Node(p) => p.kind.as_str().to_owned(),
        Member::Unresolved(_) => "?".to_owned(),
    };
    let provider = member.proxy().and_then(|p| p.provider_name.clone());
    let delay = member.proxy().and_then(|p| delays.get(p, url));
    let border = if selected { theme.primary } else { theme.border };

    v_flex()
        .id(("node", ix))
        .p_2()
        .gap_1()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(border)
        .when(selected, |this| this.bg(theme.primary.opacity(0.08)))
        .when(selectable, |this| {
            let (group_name, node) = (group.name().to_owned(), name.clone());
            this.cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .on_click(move |_, _, cx| app::select_proxy(group_name.clone(), node.clone(), cx))
        })
        .child(div().text_sm().truncate().child(name.clone()))
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().min_w_0().flex_1().truncate().child(match provider {
                    Some(provider) => format!("{kind} · {provider}"),
                    None => kind,
                }))
                .when(member.is_testable(), |this| {
                    this.child(render_delay(ix, group.name(), &name, delay.as_ref(), cx))
                }),
        )
}

/// 延迟徽标；点击重新测试这一个节点
fn render_delay(ix: usize, group: &str, name: &str, delay: Option<&DelayState>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (group, name) = (group.to_owned(), name.to_owned());
    let content = match delay {
        Some(DelayState::Testing) => Spinner::new().xsmall().into_any_element(),
        Some(state) => {
            let color = grade_color(fmt::delay_grade(state), cx);
            div().text_color(color).child(fmt::delay(state).unwrap_or_default()).into_any_element()
        }
        None => Icon::from(Lucide::Zap).xsmall().text_color(theme.muted_foreground).into_any_element(),
    };
    div()
        .id(("delay", ix))
        .px_1()
        .rounded(theme.radius)
        .cursor_pointer()
        .hover(|style| style.bg(theme.secondary))
        .child(content)
        // 不要冒泡成选择节点
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            app::core(cx).proxies().test_proxy(Some(&group), &name, None).detach();
        })
}

fn grade_color(grade: DelayGrade, cx: &App) -> Hsla {
    let theme = cx.theme();
    match grade {
        DelayGrade::Good => theme.success,
        DelayGrade::Fair => theme.warning,
        DelayGrade::Poor | DelayGrade::Bad => theme.danger,
    }
}

fn unfix(group: &str, cx: &mut App) {
    let task = app::core(cx).proxies().unfix(group);
    cx.spawn(async move |cx| {
        if let Err(e) = task.await {
            cx.update(|cx| notify::core_error(&e, cx));
        }
    })
    .detach();
}

fn icon_media(icon: Lucide) -> EmptyMedia {
    EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::from(icon))
}

fn centered(content: impl IntoElement) -> impl IntoElement {
    v_flex().size_full().items_center().justify_center().child(content)
}
