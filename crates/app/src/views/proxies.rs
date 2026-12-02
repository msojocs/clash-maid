//! 代理页：出站模式、代理组和节点、测速、组内排序与筛选、代理集（docs/06-ui.md §4）。
//! 组头和每行节点展平成行，放进虚拟列表：几千个节点也只渲染可见的几行。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use cg_core::core::manager::CoreState;
use cg_core::proxies::{DelayMap, DelayState, GroupView, Member, SortMode, arrange, test_url};
use cg_mihomo::TunnelMode;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, VirtualListScrollHandle,
    h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, px, size,
};
use rust_i18n::t;

use super::providers::ProvidersPanel;
use crate::app::{self, notify};
use crate::fmt::{self, DelayGrade};
use crate::models;

/// 自动列数时每张节点卡片的最小宽度
const NODE_MIN_WIDTH: f32 = 200.0;
/// 侧栏展开、收起时的宽度，用来估算内容区宽度
const SIDEBAR_WIDTH: (f32, f32) = (255.0, 48.0);
/// 列数的上限，也用来给每行的卡片分配元素 id
const MAX_COLUMNS: u16 = 6;

// 行高。虚拟列表要事先知道每一行的高度。
const HEADER_H: f32 = 44.0;
const FILTER_H: f32 = 40.0;
const NODE_H: f32 = 56.0;
const NODE_GAP: f32 = 8.0;
const NO_MATCH_H: f32 = 36.0;
/// 组的最后一行多留一点底边
const LAST_PAD: f32 = 4.0;
const GROUP_GAP: f32 = 12.0;
const PAGE_PAD: f32 = 16.0;

pub struct ProxiesPage {
    /// 页面可见期间持有，让代理列表定时刷新
    fresh: Option<cg_core::streams::Subscription<()>>,
    /// 收起的组
    collapsed: HashSet<String>,
    /// 组名 → 排序方式和筛选框
    tools: HashMap<String, GroupTools>,
    layout: Rc<Layout>,
    /// 数据或界面状态变了，下次渲染前重新排列
    dirty: bool,
    scroll: VirtualListScrollHandle,
    /// 正在进行的“全部测速”；drop 时取消
    testing_all: Option<Task<()>>,
    /// 有值时主体显示代理集而不是代理组
    providers: Option<(Entity<ProvidersPanel>, Subscription)>,
    starting: bool,
    _subscriptions: Vec<Subscription>,
}

#[derive(Default)]
struct GroupTools {
    sort: SortMode,
    filter: Option<(Entity<InputState>, Subscription)>,
}

impl GroupTools {
    fn query(&self, cx: &App) -> SharedString {
        self.filter.as_ref().map(|(state, _)| state.read(cx).value()).unwrap_or_default()
    }
}

#[derive(Default)]
struct Layout {
    columns: u16,
    groups: Vec<Arc<GroupView>>,
    /// 每个组筛选、排序之后的成员序号
    arranged: Vec<Vec<usize>>,
    rows: Vec<Row>,
    sizes: Rc<Vec<Size<Pixels>>>,
}

enum Row {
    Gap(f32),
    /// 组的一部分；`last` 是组的最后一行，画卡片的底边
    Group {
        group: usize,
        part: Part,
        last: bool,
    },
}

enum Part {
    Header,
    Filter,
    /// `arranged[group]` 中的一段
    Nodes(Range<usize>),
    NoMatch,
}

impl Row {
    fn height(&self) -> f32 {
        match self {
            Self::Gap(h) => *h,
            Self::Group { part: Part::Header, .. } => HEADER_H,
            Self::Group { part, last, .. } => {
                let h = match part {
                    Part::Filter => FILTER_H,
                    Part::Nodes(_) => NODE_H + NODE_GAP,
                    _ => NO_MATCH_H,
                };
                if *last { h + LAST_PAD } else { h }
            }
        }
    }
}

impl ProxiesPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.proxies, |this, _, cx| this.invalidate(cx)),
            cx.observe(&models.delays, |this, _, cx| {
                // 只有按延迟排序的组需要重新排列，其余只是徽标变化
                if this.tools.values().any(|t| t.sort == SortMode::Delay) {
                    this.dirty = true;
                }
                cx.notify();
            }),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.base, |_, _, cx| cx.notify()),
            cx.observe(&models.settings, |this, _, cx| this.invalidate(cx)),
        ];
        Self {
            fresh: None,
            collapsed: HashSet::new(),
            tools: HashMap::new(),
            layout: Rc::default(),
            dirty: true,
            scroll: VirtualListScrollHandle::new(),
            testing_all: None,
            providers: None,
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

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        cx.notify();
    }

    fn rebuild(&mut self, columns: u16, cx: &App) {
        self.dirty = false;
        let models = app::models(cx);
        let view = models.proxies.read(cx).get();
        let delays = models.delays.read(cx).get();
        let settings = models::settings(cx);
        let columns = usize::from(columns.max(1));

        let groups: Vec<Arc<GroupView>> = view.visible_groups().cloned().collect();
        let mut arranged = Vec::with_capacity(groups.len());
        let mut rows = vec![Row::Gap(PAGE_PAD)];
        for (gi, group) in groups.iter().enumerate() {
            if gi > 0 {
                rows.push(Row::Gap(GROUP_GAP));
            }
            let tools = self.tools.get(group.name());
            let (sort, query) = tools.map(|t| (t.sort, t.query(cx))).unwrap_or_default();
            let url = test_url(None, Some(&group.group), &settings.latency);
            let picked = arrange(group, sort, &query, delays, &url);

            let part = |part| Row::Group { group: gi, part, last: false };
            rows.push(part(Part::Header));
            if !self.collapsed.contains(group.name()) {
                if tools.is_some_and(|t| t.filter.is_some()) {
                    rows.push(part(Part::Filter));
                }
                if picked.is_empty() {
                    rows.push(part(Part::NoMatch));
                }
                for start in (0..picked.len()).step_by(columns) {
                    rows.push(part(Part::Nodes(start..(start + columns).min(picked.len()))));
                }
            }
            if let Some(Row::Group { last, .. }) = rows.last_mut() {
                *last = true;
            }
            arranged.push(picked);
        }
        rows.push(Row::Gap(PAGE_PAD));

        let sizes = rows.iter().map(|row| size(px(0.), px(row.height()))).collect();
        self.layout = Rc::new(Layout { columns: columns as u16, groups, arranged, rows, sizes: Rc::new(sizes) });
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

    fn toggle_providers(&mut self, cx: &mut Context<Self>) {
        if self.providers.take().is_none() {
            let panel = cx.new(ProvidersPanel::new);
            let subscription = cx.observe(&panel, |_, _, cx| cx.notify());
            self.providers = Some((panel, subscription));
        }
        cx.notify();
    }

    fn toggle_group(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(name) {
            self.collapsed.insert(name.to_owned());
        }
        self.invalidate(cx);
    }

    fn cycle_sort(&mut self, name: &str, cx: &mut Context<Self>) {
        let tools = self.tools.entry(name.to_owned()).or_default();
        tools.sort = tools.sort.next();
        self.invalidate(cx);
    }

    /// 打开或关闭组的筛选框；关闭时清空筛选
    fn toggle_filter(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let tools = self.tools.entry(name.to_owned()).or_default();
        if tools.filter.take().is_none() {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(t!("proxies.filter_placeholder")));
            state.update(cx, |state, cx| state.focus(window, cx));
            let subscription = cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.invalidate(cx);
                }
            });
            tools.filter = Some((state, subscription));
            self.collapsed.remove(name);
        }
        self.invalidate(cx);
    }

    /// 滚动到组的当前节点。组收起时先展开；当前节点被筛选掉时清空筛选。
    fn locate(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.collapsed.remove(name) {
            self.dirty = true;
        }
        let mut row = self.current_row(name, cx);
        if row.is_none()
            && let Some((state, _)) = self.tools.get(name).and_then(|t| t.filter.as_ref())
        {
            state.update(cx, |state, cx| state.set_value("", window, cx));
            self.dirty = true;
            row = self.current_row(name, cx);
        }
        if let Some(row) = row {
            self.scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// 当前节点所在的行
    fn current_row(&mut self, name: &str, cx: &App) -> Option<usize> {
        if self.dirty {
            self.rebuild(self.layout.columns, cx);
        }
        let layout = &self.layout;
        let gi = layout.groups.iter().position(|g| g.name() == name)?;
        let group = &layout.groups[gi];
        let now = group.group.now.as_deref()?;
        let member = group.members.iter().position(|m| m.name() == now)?;
        layout.rows.iter().position(|row| match row {
            Row::Group { group, part: Part::Nodes(range), .. } => {
                *group == gi && layout.arranged[gi][range.clone()].contains(&member)
            }
            _ => false,
        })
    }

    fn render_header(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let base = models::base(cx);
        let mode = base.mode().to_owned();
        let has_providers = running && !app::models(cx).proxies.read(cx).get().providers.is_empty();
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
                    .map(|this| match &self.providers {
                        Some((panel, _)) => {
                            let updating = panel.read(cx).updating();
                            let panel = panel.clone();
                            this.child(
                                Button::new("update-providers")
                                    .small()
                                    .ghost()
                                    .icon(Icon::from(Lucide::RefreshCw))
                                    .label(SharedString::from(t!("providers.update_all")))
                                    .loading(updating)
                                    .disabled(!running || updating)
                                    .on_click(move |_, _, cx| panel.update(cx, |panel, cx| panel.update_all(cx))),
                            )
                        }
                        None => this.child(
                            Button::new("test-all")
                                .small()
                                .ghost()
                                .icon(Icon::from(Lucide::Zap))
                                .label(SharedString::from(t!("proxies.test_all")))
                                .loading(self.testing_all.is_some())
                                .disabled(!running || self.testing_all.is_some())
                                .on_click(cx.listener(|this, _, _, cx| this.test_all(cx))),
                        ),
                    })
                    .when(has_providers || self.providers.is_some(), |this| {
                        this.child(
                            Button::new("providers")
                                .small()
                                .ghost()
                                .icon(Icon::from(Lucide::Package))
                                .label(SharedString::from(t!("providers.title")))
                                .selected(self.providers.is_some())
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_providers(cx))),
                        )
                    })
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

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let sizes = self.layout.sizes.clone();
        div()
            .relative()
            .size_full()
            .child(
                v_virtual_list(cx.entity(), "groups", sizes, |this, range, _, cx| {
                    let layout = this.layout.clone();
                    range.map(|ix| this.render_row(&layout, ix, cx)).collect::<Vec<_>>()
                })
                .track_scroll(&self.scroll),
            )
            .child(Scrollbar::vertical(&self.scroll))
    }

    fn render_row(&self, layout: &Layout, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = &layout.rows[ix];
        let outer = div().w_full().h(px(row.height())).px_4();
        let Row::Group { group: gi, part, last } = row else {
            return outer.into_any_element();
        };
        let group = &layout.groups[*gi];
        let theme = cx.theme();
        let frame = div()
            .size_full()
            .border_color(theme.border)
            .border_x_1()
            .when(matches!(part, Part::Header), |this| this.border_t_1().rounded_t(theme.radius_lg))
            .when(*last, |this| this.border_b_1().rounded_b(theme.radius_lg));

        let content = match part {
            Part::Header => self.render_group_header(*gi, group, &layout.arranged[*gi], frame, cx).into_any_element(),
            Part::Filter => {
                let state = self.tools.get(group.name()).and_then(|t| t.filter.as_ref()).map(|(s, _)| s.clone());
                frame
                    .px_3()
                    .pb_1()
                    .when_some(state, |this, state| {
                        this.child(
                            Input::new(&state).small().prefix(Icon::from(Lucide::Search).small()).cleanable(true),
                        )
                    })
                    .into_any_element()
            }
            Part::NoMatch => frame
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(t!("proxies.no_match")))
                .into_any_element(),
            Part::Nodes(range) => {
                let settings = models::settings(cx);
                let url = test_url(None, Some(&group.group), &settings.latency);
                let delays = app::models(cx).delays.read(cx).get().clone();
                let members = &layout.arranged[*gi][range.clone()];
                let cards: Vec<AnyElement> = members
                    .iter()
                    .enumerate()
                    .map(|(col, &mi)| {
                        let id = ix * usize::from(MAX_COLUMNS) + col;
                        render_node(id, group, &group.members[mi], &url, &delays, cx).into_any_element()
                    })
                    .collect();
                frame.px_3().child(div().grid().grid_cols(layout.columns).gap_2().children(cards)).into_any_element()
            }
        };
        outer.child(content).into_any_element()
    }

    fn render_group_header(
        &self,
        gi: usize,
        group: &Arc<GroupView>,
        arranged: &[usize],
        frame: Div,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = models::settings(cx);
        let url = test_url(None, Some(&group.group), &settings.latency);
        let delays = app::models(cx).delays.read(cx).get();
        let testing = group.members.iter().any(|m| delays.is_testing(m.name(), &url));
        let name = group.name().to_owned();
        let collapsed = self.collapsed.contains(&name);
        let tools = self.tools.get(&name);
        let sort = tools.map(|t| t.sort).unwrap_or_default();
        let filtering = tools.is_some_and(|t| t.filter.is_some());
        let count = if arranged.len() == group.members.len() {
            t!("proxies.nodes", n = group.members.len())
        } else {
            t!("proxies.nodes_filtered", shown = arranged.len(), n = group.members.len())
        };
        let theme = cx.theme();
        let listener = |f: fn(&mut Self, &str, &mut Window, &mut Context<Self>)| {
            let name = name.clone();
            cx.listener(move |this, _, window, cx| f(this, &name, window, cx))
        };

        frame
            .id(("group-header", gi))
            .flex()
            .items_center()
            .px_3()
            .gap_2()
            .cursor_pointer()
            .child(Icon::from(if collapsed { Lucide::ChevronRight } else { Lucide::ChevronDown }).small())
            .child(div().flex_shrink_0().font_semibold().child(name.clone()))
            .child(Tag::secondary().small().child(group.group.kind.as_str().to_owned()))
            .when_some(group.group.now.clone(), |this, now| {
                this.child(div().min_w_0().truncate().text_sm().text_color(theme.muted_foreground).child(now))
            })
            .when(group.group.fixed.as_deref().is_some_and(|f| !f.is_empty()), |this| {
                let group_name = name.clone();
                this.child(Tag::info().small().child(SharedString::from(t!("proxies.fixed")))).child(
                    Button::new(("unfix", gi))
                        .xsmall()
                        .ghost()
                        .label(SharedString::from(t!("proxies.unfix")))
                        .on_click(move |_, _, cx| unfix(&group_name, cx)),
                )
            })
            .child(div().flex_1())
            .child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(SharedString::from(count)))
            .child(
                Button::new(("sort", gi))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(sort_icon(sort)))
                    .selected(sort != SortMode::Default)
                    .tooltip(SharedString::from(t!(format!("proxies.sort_{}", sort.as_str()))))
                    .on_click(listener(|this, name, _, cx| this.cycle_sort(name, cx))),
            )
            .child(
                Button::new(("filter", gi))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::ListFilter))
                    .selected(filtering)
                    .tooltip(SharedString::from(t!("proxies.filter")))
                    .on_click(listener(Self::toggle_filter)),
            )
            .child(
                Button::new(("locate", gi))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::LocateFixed))
                    .tooltip(SharedString::from(t!("proxies.locate")))
                    .disabled(group.group.now.is_none())
                    .on_click(listener(Self::locate)),
            )
            .child({
                let group_name = name.clone();
                Button::new(("test-group", gi))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::Zap))
                    .tooltip(SharedString::from(t!("proxies.test_group")))
                    .loading(testing)
                    .disabled(testing)
                    .on_click(move |_, _, cx| app::core(cx).proxies().test_group(&group_name, None).detach())
            })
            .on_click(listener(|this, name, _, cx| this.toggle_group(name, cx)))
    }

    fn columns(&self, window: &Window, cx: &App) -> u16 {
        let ui = &models::settings(cx).ui;
        if ui.proxy_columns > 0 {
            return u16::from(ui.proxy_columns).min(MAX_COLUMNS);
        }
        let sidebar = if ui.sidebar_collapsed { SIDEBAR_WIDTH.1 } else { SIDEBAR_WIDTH.0 };
        let width: f32 = window.viewport_size().width.into();
        // 两边的内边距和卡片的边框
        let content = (width - sidebar - 64.0).max(NODE_MIN_WIDTH);
        ((content / NODE_MIN_WIDTH) as u16).clamp(1, MAX_COLUMNS)
    }
}

impl Render for ProxiesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let models = app::models(cx);
        let run = models.run.read(cx).get().clone();
        let mode = models.proxies.read(cx).get().mode;
        let running = run.core.is_running();

        let body = if !running {
            self.render_not_running(&run.core, cx).into_any_element()
        } else if let Some((panel, _)) = &self.providers {
            panel.clone().into_any_element()
        } else if mode == TunnelMode::Direct {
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
            let columns = self.columns(window, cx);
            if self.dirty || columns != self.layout.columns {
                self.rebuild(columns, cx);
            }
            if self.layout.groups.is_empty() {
                centered(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(icon_media(Lucide::Inbox))
                            .title(EmptyTitle::new().child(SharedString::from(t!("proxies.empty")))),
                    ),
                )
                .into_any_element()
            } else {
                self.render_list(cx).into_any_element()
            }
        };

        v_flex().size_full().child(self.render_header(running, cx)).child(div().flex_1().min_h_0().child(body))
    }
}

fn sort_icon(sort: SortMode) -> Lucide {
    match sort {
        SortMode::Default => Lucide::ArrowUpDown,
        SortMode::Delay => Lucide::Timer,
        SortMode::Name => Lucide::ArrowDownAZ,
    }
}

fn render_node(
    id: usize,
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
    let mut info = match member {
        Member::Group(p) | Member::Node(p) => p.kind.as_str().to_owned(),
        Member::Unresolved(_) => "?".to_owned(),
    };
    if let Some(p) = member.proxy() {
        if p.udp && !p.kind.is_builtin() {
            info.push_str(" · UDP");
        }
        if let Some(provider) = &p.provider_name {
            info.push_str(" · ");
            info.push_str(provider);
        }
    }
    let delay = member.proxy().and_then(|p| delays.get(p, url));
    let border = if selected { theme.primary } else { theme.border };

    v_flex()
        .id(("node", id))
        .h(px(NODE_H))
        .px_2()
        .gap_1()
        .justify_center()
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
                .child(div().min_w_0().flex_1().truncate().child(info))
                .when(member.is_testable(), |this| {
                    this.child(render_delay(id, group.name(), &name, delay.as_ref(), cx))
                }),
        )
}

/// 延迟徽标；点击重新测试这一个节点
fn render_delay(id: usize, group: &str, name: &str, delay: Option<&DelayState>, cx: &App) -> impl IntoElement {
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
        .id(("delay", id))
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
