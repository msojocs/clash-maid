//! 代理页：出站模式、代理组和节点、测速、组内排序与筛选、代理集（docs/06-ui.md §4）。
//! 组头和每行节点展平成行，放进虚拟列表：几千个节点也只渲染可见的几行。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cm_config::Uid;
use cm_config::profile::{LoadBalanceStrategy, PROXY_POOL_GROUP, ProxyPool, ProxyPoolMode};
use cm_core::proxies::{DelayMap, DelayState, GLOBAL, GroupView, Member, SortMode, arrange, test_url};
use cm_mihomo::TunnelMode;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::animation::ease_out_cubic;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, VirtualListScrollHandle,
    h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, Context, Div, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Transformation, Window, div, img, percentage, px,
    size,
};
use rust_i18n::t;

use super::common::{auto_columns, delay_badge, empty, not_running};
use super::providers::ProvidersPanel;
use crate::app::{self, notify};
use crate::models;

/// 自动列数时每张节点卡片的最小宽度
const NODE_MIN_WIDTH: f32 = 200.0;
/// 列数的上限，也用来给每行的卡片分配元素 id
pub(super) const MAX_COLUMNS: u16 = 6;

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
/// 代理组展开/收起动画时长、帧间隔与单次动画最大参与高度（避免超大组瞬间闪过）
const GROUP_ANIM_DURATION: Duration = Duration::from_millis(200);
const GROUP_ANIM_FRAME: Duration = Duration::from_millis(16);
const GROUP_ANIM_MAX_HEIGHT: f32 = 640.0;

#[derive(Clone, Copy)]
struct GroupAnim {
    started: Instant,
    from: f32,
    to: f32,
}

impl GroupAnim {
    fn progress(&self) -> f32 {
        let raw = (self.started.elapsed().as_secs_f32() / GROUP_ANIM_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        self.from + (self.to - self.from) * ease_out_cubic(raw)
    }

    fn finished(&self) -> bool {
        self.started.elapsed() >= GROUP_ANIM_DURATION
    }
}

pub struct ProxiesPage {
    /// 页面可见期间持有，让代理列表定时刷新
    fresh: Option<cm_core::streams::Subscription<()>>,
    /// 收起的组
    collapsed: HashSet<String>,
    /// 正在播放展开/收起高度动画的组
    group_anims: HashMap<String, GroupAnim>,
    /// 驱动折叠/展开动画的帧任务；所有动画结束后自动停止
    anim_task: Option<Task<()>>,
    /// 组名 → 排序方式和筛选框
    tools: HashMap<String, GroupTools>,
    layout: Rc<Layout>,
    /// 数据或界面状态变了，下次渲染前重新排列
    dirty: bool,
    scroll: VirtualListScrollHandle,
    /// 正在进行的“全部测速”；drop 时取消
    testing_all: Option<Task<()>>,
    /// 正在执行“测速本组”的组名；单独测某一个节点时不计入
    testing_groups: HashMap<String, Task<()>>,
    /// 正在手动刷新代理列表
    refreshing: Option<Task<()>>,
    /// 有值时主体显示代理集而不是代理组
    providers: Option<(Entity<ProvidersPanel>, Subscription)>,
    /// 链式代理编辑面板是否展开
    chain_open: bool,
    /// 当前正在编辑的链式代理节点（入口 → … → 出口）
    chain_draft: Vec<String>,
    /// `chain_draft` 对应的订阅 uid；切换订阅时自动同步
    chain_profile: Option<Uid>,
    /// 正在应用链式代理；drop 时取消
    applying_chain: Option<Task<()>>,
    /// 集合代理编辑面板是否展开
    pool_open: bool,
    /// 当前正在编辑的集合代理配置
    pool_draft: ProxyPool,
    /// `pool_draft` 对应的订阅 uid；切换订阅时自动同步
    pool_profile: Option<Uid>,
    /// 正在应用集合代理；drop 时取消
    applying_pool: Option<Task<()>>,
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
            cx.observe(&models.profiles, |this, _, cx| {
                this.sync_chain_profile(cx);
                this.sync_pool_profile(cx);
                cx.notify();
            }),
            cx.observe(&models.settings, |this, _, cx| this.invalidate(cx)),
            cx.observe(&models.icons, |_, _, cx| cx.notify()),
        ];
        let mut page = Self {
            fresh: None,
            collapsed: HashSet::new(),
            group_anims: HashMap::new(),
            anim_task: None,
            tools: HashMap::new(),
            layout: Rc::default(),
            dirty: true,
            scroll: VirtualListScrollHandle::new(),
            testing_all: None,
            testing_groups: HashMap::new(),
            refreshing: None,
            providers: None,
            chain_open: false,
            chain_draft: Vec::new(),
            chain_profile: None,
            applying_chain: None,
            pool_open: false,
            pool_draft: ProxyPool::default(),
            pool_profile: None,
            applying_pool: None,
            _subscriptions: subscriptions,
        };
        page.sync_chain_profile(cx);
        page.sync_pool_profile(cx);
        page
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

    /// 重新排列后请求组图标，准备好时模型通知重绘
    fn load_icons(&self, cx: &mut Context<Self>) {
        if !models::settings(cx).ui.group_icons {
            return;
        }
        let icons: Vec<String> = self.layout.groups.iter().filter_map(|g| g.group.icon.clone()).collect();
        if !icons.is_empty() {
            let model = app::models(cx).icons.clone();
            model.update(cx, |model, cx| model.load(icons.iter().map(String::as_str), cx));
        }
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
        let mut sizes = vec![size(px(0.), px(PAGE_PAD))];
        for (gi, group) in groups.iter().enumerate() {
            if gi > 0 {
                rows.push(Row::Gap(GROUP_GAP));
                sizes.push(size(px(0.), px(GROUP_GAP)));
            }
            let tools = self.tools.get(group.name());
            let (sort, query) = tools.map(|t| (t.sort, t.query(cx))).unwrap_or_default();
            let url = test_url(None, Some(&group.group), &settings.latency);
            let picked = arrange(group, sort, &query, delays, &url);

            let part = |part| Row::Group { group: gi, part, last: false };
            rows.push(part(Part::Header));
            sizes.push(size(px(0.), px(HEADER_H)));

            let animating = self.group_anims.contains_key(group.name());
            if !self.collapsed.contains(group.name()) || animating {
                let mut body = Vec::new();
                if tools.is_some_and(|t| t.filter.is_some()) {
                    body.push(part(Part::Filter));
                }
                if picked.is_empty() {
                    body.push(part(Part::NoMatch));
                }
                for start in (0..picked.len()).step_by(columns) {
                    body.push(part(Part::Nodes(start..(start + columns).min(picked.len()))));
                }
                if animating {
                    let progress = self.group_progress(group.name());
                    let total_h: f32 = body.iter().map(Row::height).sum();
                    let mut budget = total_h.min(GROUP_ANIM_MAX_HEIGHT) * progress;
                    for row in body {
                        if budget <= 0.5 {
                            break;
                        }
                        let shown = row.height().min(budget);
                        budget -= shown;
                        rows.push(row);
                        sizes.push(size(px(0.), px(shown)));
                    }
                } else {
                    for row in body {
                        let h = row.height();
                        rows.push(row);
                        sizes.push(size(px(0.), px(h)));
                    }
                }
            }
            if let Some(Row::Group { last, .. }) = rows.last_mut() {
                *last = true;
            }
            arranged.push(picked);
        }
        rows.push(Row::Gap(PAGE_PAD));
        sizes.push(size(px(0.), px(PAGE_PAD)));

        self.layout = Rc::new(Layout { columns: columns as u16, groups, arranged, rows, sizes: Rc::new(sizes) });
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

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing.is_some() {
            return;
        }
        let task = app::core(cx).proxies().refresh();
        self.refreshing = Some(cx.spawn(async move |this, cx| {
            let _ = task.await;
            let _ = this.update(cx, |this, cx| {
                this.refreshing = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn test_group(&mut self, name: String, cx: &mut Context<Self>) {
        if self.testing_groups.contains_key(&name) {
            return;
        }
        let task = app::core(cx).proxies().test_group(&name, None);
        let key = name.clone();
        self.testing_groups.insert(
            name,
            cx.spawn(async move |this, cx| {
                let _ = task.await;
                let _ = this.update(cx, |this, cx| {
                    this.testing_groups.remove(&key);
                    cx.notify();
                });
            }),
        );
        cx.notify();
    }

    fn toggle_providers(&mut self, cx: &mut Context<Self>) {
        if self.providers.take().is_none() {
            self.chain_open = false;
            let panel = cx.new(ProvidersPanel::new);
            let subscription = cx.observe(&panel, |_, _, cx| cx.notify());
            self.providers = Some((panel, subscription));
        }
        cx.notify();
    }

    fn saved_chain(&self, cx: &App) -> (Option<Uid>, Vec<String>) {
        let profiles = app::models(cx).profiles.read(cx).get();
        match profiles.current_item() {
            Some(item) => (Some(item.uid.clone()), item.proxy_chain.clone()),
            None => (None, Vec::new()),
        }
    }

    /// 切换订阅或外部更新链式代理时同步草稿
    fn sync_chain_profile(&mut self, cx: &App) {
        let (uid, saved) = self.saved_chain(cx);
        if self.chain_profile != uid || !self.chain_open {
            self.chain_profile = uid;
            self.chain_draft = saved;
        }
    }

    fn toggle_chain(&mut self, cx: &mut Context<Self>) {
        self.chain_open = !self.chain_open;
        if self.chain_open {
            self.pool_open = false;
            self.providers = None;
            let (uid, saved) = self.saved_chain(cx);
            self.chain_profile = uid;
            self.chain_draft = saved;
        }
        cx.notify();
    }

    fn toggle_chain_node(&mut self, name: String, cx: &mut Context<Self>) {
        if let Some(pos) = self.chain_draft.iter().position(|n| n == &name) {
            self.chain_draft.remove(pos);
        } else {
            self.chain_draft.push(name);
        }
        cx.notify();
    }

    fn move_chain_node(&mut self, ix: usize, delta: isize, cx: &mut Context<Self>) {
        let Some(target) = ix.checked_add_signed(delta) else { return };
        if ix < self.chain_draft.len() && target < self.chain_draft.len() {
            self.chain_draft.swap(ix, target);
            cx.notify();
        }
    }

    fn remove_chain_node(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.chain_draft.len() {
            self.chain_draft.remove(ix);
            cx.notify();
        }
    }

    fn reset_chain(&mut self, cx: &mut Context<Self>) {
        let (uid, saved) = self.saved_chain(cx);
        self.chain_profile = uid;
        self.chain_draft = saved;
        cx.notify();
    }

    fn apply_chain(&mut self, nodes: Vec<String>, cx: &mut Context<Self>) {
        if self.applying_chain.is_some() {
            return;
        }
        let Some(uid) = self.saved_chain(cx).0 else { return };
        let normalized = cm_config::profile::normalize_proxy_chain(nodes);
        let activating = normalized.len() >= 2;
        let exit_node = activating.then(|| normalized.last().cloned()).flatten();
        let target_nodes = if activating { normalized } else { Vec::new() };
        let task = app::core(cx).profiles().set_proxy_chain(uid, target_nodes.clone());
        self.applying_chain = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.applying_chain = None;
                match result {
                    Ok(report) => {
                        this.chain_draft = target_nodes.clone();
                        if activating {
                            notify::success(t!("proxies.chain.applied"), cx);
                            if let Some(report) = report {
                                let chain_warns: Vec<&str> = report
                                    .warnings
                                    .iter()
                                    .map(String::as_str)
                                    .filter(|w| w.starts_with("proxy chain:"))
                                    .collect();
                                if !chain_warns.is_empty() {
                                    notify::warning(chain_warns.join("\n"), cx);
                                }
                            }
                            if let Some(exit) = exit_node {
                                select_exit_node(&exit, cx);
                            }
                        } else {
                            notify::success(t!("proxies.chain.disabled"), cx);
                        }
                    }
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn saved_pool(&self, cx: &App) -> (Option<Uid>, ProxyPool) {
        let profiles = app::models(cx).profiles.read(cx).get();
        match profiles.current_item() {
            Some(item) => (Some(item.uid.clone()), item.proxy_pool.clone()),
            None => (None, ProxyPool::default()),
        }
    }

    /// 切换订阅或外部更新集合代理时同步草稿
    fn sync_pool_profile(&mut self, cx: &App) {
        let (uid, saved) = self.saved_pool(cx);
        if self.pool_profile != uid || !self.pool_open {
            self.pool_profile = uid;
            self.pool_draft = saved;
        }
    }

    fn toggle_pool(&mut self, cx: &mut Context<Self>) {
        self.pool_open = !self.pool_open;
        if self.pool_open {
            self.chain_open = false;
            self.providers = None;
            let (uid, saved) = self.saved_pool(cx);
            self.pool_profile = uid;
            self.pool_draft = saved;
        }
        cx.notify();
    }

    fn toggle_pool_node(&mut self, name: String, cx: &mut Context<Self>) {
        if let Some(pos) = self.pool_draft.nodes.iter().position(|n| n == &name) {
            self.pool_draft.nodes.remove(pos);
        } else {
            self.pool_draft.nodes.push(name);
        }
        cx.notify();
    }

    fn move_pool_node(&mut self, ix: usize, delta: isize, cx: &mut Context<Self>) {
        let Some(target) = ix.checked_add_signed(delta) else { return };
        if ix < self.pool_draft.nodes.len() && target < self.pool_draft.nodes.len() {
            self.pool_draft.nodes.swap(ix, target);
            cx.notify();
        }
    }

    fn remove_pool_node(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.pool_draft.nodes.len() {
            self.pool_draft.nodes.remove(ix);
            cx.notify();
        }
    }

    fn set_pool_mode(&mut self, mode: ProxyPoolMode, cx: &mut Context<Self>) {
        if self.pool_draft.mode != mode {
            self.pool_draft.mode = mode;
            cx.notify();
        }
    }

    fn set_pool_strategy(&mut self, strategy: LoadBalanceStrategy, cx: &mut Context<Self>) {
        if self.pool_draft.strategy != strategy {
            self.pool_draft.strategy = strategy;
            cx.notify();
        }
    }

    fn reset_pool(&mut self, cx: &mut Context<Self>) {
        let (uid, saved) = self.saved_pool(cx);
        self.pool_profile = uid;
        self.pool_draft = saved;
        cx.notify();
    }

    fn apply_pool(&mut self, pool: ProxyPool, cx: &mut Context<Self>) {
        if self.applying_pool.is_some() {
            return;
        }
        let Some(uid) = self.saved_pool(cx).0 else { return };
        let target = pool.normalized();
        let activating = target.is_active();
        let task = app::core(cx).profiles().set_proxy_pool(uid, target.clone());
        self.applying_pool = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.applying_pool = None;
                match result {
                    Ok(report) => {
                        this.pool_draft = target.clone();
                        if activating {
                            notify::success(t!("proxies.pool.applied"), cx);
                            if let Some(report) = report {
                                let pool_warns: Vec<&str> = report
                                    .warnings
                                    .iter()
                                    .map(String::as_str)
                                    .filter(|w| w.starts_with("proxy pool:") || w.contains(PROXY_POOL_GROUP))
                                    .collect();
                                if !pool_warns.is_empty() {
                                    notify::warning(pool_warns.join("\n"), cx);
                                }
                            }
                            select_pool_group(&target.nodes, cx);
                        } else {
                            notify::success(t!("proxies.pool.disabled"), cx);
                        }
                    }
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn group_progress(&self, name: &str) -> f32 {
        match self.group_anims.get(name) {
            Some(anim) => anim.progress(),
            None if self.collapsed.contains(name) => 0.0,
            None => 1.0,
        }
    }

    fn start_group_anim(&mut self, name: &str, expanding: bool, cx: &mut Context<Self>) {
        let from = self.group_progress(name);
        let to = if expanding { 1.0 } else { 0.0 };
        self.group_anims.insert(name.to_owned(), GroupAnim { started: Instant::now(), from, to });
        self.ensure_anim_loop(cx);
    }

    fn ensure_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.anim_task.is_some() || self.group_anims.is_empty() {
            return;
        }
        self.anim_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(GROUP_ANIM_FRAME).await;
                let keep_going = this.update(cx, |this, cx| {
                    this.group_anims.retain(|_, anim| !anim.finished());
                    this.invalidate(cx);
                    let more = !this.group_anims.is_empty();
                    if !more {
                        this.anim_task = None;
                    }
                    more
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn toggle_group(&mut self, name: &str, cx: &mut Context<Self>) {
        let expanding = self.collapsed.contains(name);
        self.start_group_anim(name, expanding, cx);
        if expanding {
            self.collapsed.remove(name);
        } else {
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
            if self.collapsed.contains(name) {
                self.start_group_anim(name, true, cx);
                self.collapsed.remove(name);
            }
        }
        self.invalidate(cx);
    }

    /// 滚动到组的当前节点。组收起时先展开；当前节点被筛选掉时清空筛选。
    fn locate(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.collapsed.contains(name) {
            self.start_group_anim(name, true, cx);
            self.collapsed.remove(name);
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
        let (has_profile, saved_chain_len) = {
            let (uid, chain) = self.saved_chain(cx);
            (uid.is_some(), chain.len())
        };
        let saved_pool_len = self.saved_pool(cx).1.nodes.len();
        let chain_label: SharedString = if saved_chain_len >= 2 {
            t!("proxies.chain.title_count", n = saved_chain_len).into()
        } else {
            t!("proxies.chain.title").into()
        };
        let pool_label: SharedString = if saved_pool_len >= 2 {
            t!("proxies.pool.title_count", n = saved_pool_len).into()
        } else {
            t!("proxies.pool.title").into()
        };
        let modes = [TunnelMode::Rule, TunnelMode::Global, TunnelMode::Direct];
        let buttons = modes.iter().map(|m| {
            Button::new(m.as_str())
                .cursor_pointer()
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
                            let updating = panel.read(cx).updating_all();
                            let panel = panel.clone();
                            this.child(
                                Button::new("update-providers")
                                    .small()
                                    .ghost()
                                    .icon(Icon::from(Lucide::RefreshCw))
                                    .loading_icon(Icon::from(Lucide::RefreshCw))
                                    .label(SharedString::from(t!("providers.update_all")))
                                    .loading(updating)
                                    .disabled(!running || updating)
                                    .when(running && !updating, |this| this.cursor_pointer())
                                    .on_click(move |_, _, cx| panel.update(cx, |panel, cx| panel.update_all(cx))),
                            )
                        }
                        None => {
                            let testing_all = self.testing_all.is_some();
                            this.child(
                                Button::new("test-all")
                                    .small()
                                    .ghost()
                                    .icon(Icon::from(Lucide::Zap))
                                    .label(SharedString::from(t!("proxies.test_all")))
                                    .loading(testing_all)
                                    .disabled(!running || testing_all)
                                    .when(running && !testing_all, |this| this.cursor_pointer())
                                    .on_click(cx.listener(|this, _, _, cx| this.test_all(cx))),
                            )
                        }
                    })
                    .when(running && has_profile, |this| {
                        this.child(
                            Button::new("proxy-chain")
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::Link))
                                .label(chain_label)
                                .selected(self.chain_open || saved_chain_len >= 2)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_chain(cx))),
                        )
                        .child(
                            Button::new("proxy-pool")
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::Layers))
                                .label(pool_label)
                                .selected(self.pool_open || saved_pool_len >= 2)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_pool(cx))),
                        )
                    })
                    .when(has_providers || self.providers.is_some(), |this| {
                        this.child(
                            Button::new("providers")
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::Package))
                                .label(SharedString::from(t!("providers.title")))
                                .selected(self.providers.is_some())
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_providers(cx))),
                        )
                    })
                    .child({
                        let refreshing = self.refreshing.is_some();
                        Button::new("refresh")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::RefreshCw))
                            .loading_icon(Icon::from(Lucide::RefreshCw))
                            .tooltip(SharedString::from(t!("common.refresh")))
                            .loading(refreshing)
                            .disabled(!running || refreshing)
                            .when(running && !refreshing, |this| this.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                    }),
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
        let full_h = px(row.height());
        let cur_h = layout.sizes[ix].height;
        let Row::Group { group: gi, part, last } = row else {
            return div().w_full().h(cur_h).px_4().into_any_element();
        };
        let group = &layout.groups[*gi];
        let clipped = cur_h < full_h;
        let (border, radius_lg) = (cx.theme().border, cx.theme().radius_lg);
        let outer = div().w_full().h(cur_h).px_4();

        // 被底部裁剪的那一行：外框承载左右/底边框并 overflow_hidden，内部内容保持完整高度避免节点卡片被压扁
        let frame = if clipped {
            div().w_full().h(full_h)
        } else {
            div()
                .size_full()
                .border_color(border)
                .border_x_1()
                .when(matches!(part, Part::Header), |this| this.border_t_1().rounded_t(radius_lg))
                .when(*last, |this| this.border_b_1().rounded_b(radius_lg))
        };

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
                .text_color(cx.theme().muted_foreground)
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
                        self.render_node(id, group, &group.members[mi], &url, &delays, cx).into_any_element()
                    })
                    .collect();
                frame.px_3().child(div().grid().grid_cols(layout.columns).gap_2().children(cards)).into_any_element()
            }
        };
        let body = if clipped {
            div()
                .size_full()
                .border_color(border)
                .border_x_1()
                .when(*last, |this| this.border_b_1().rounded_b(radius_lg))
                .overflow_hidden()
                .child(content)
                .into_any_element()
        } else {
            content
        };
        outer.child(body).into_any_element()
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
        let name = group.name().to_owned();
        let testing = self.testing_groups.contains_key(&name);
        let progress = self.group_progress(&name);
        let tools = self.tools.get(&name);
        let sort = tools.map(|t| t.sort).unwrap_or_default();
        let filtering = tools.is_some_and(|t| t.filter.is_some());
        let icons = app::models(cx).icons.read(cx);
        let icon = group.group.icon.as_deref().filter(|_| settings.ui.group_icons).and_then(|icon| icons.path(icon));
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

        let chevron =
            Icon::from(Lucide::ChevronRight).small().transform(Transformation::rotate(percentage(0.25 * progress)));

        frame
            .id(("group-header", gi))
            .flex()
            .items_center()
            .px_3()
            .gap_2()
            .cursor_pointer()
            .child(chevron)
            .when_some(icon, |this, icon| this.child(img(icon).size_5().flex_shrink_0()))
            .child(div().flex_shrink_0().font_semibold().child(name.clone()))
            .child(Tag::secondary().small().child(group.group.kind.as_str().to_owned()))
            .when_some(group.group.now.clone(), |this, now| {
                this.child(div().min_w_0().truncate().text_sm().text_color(theme.muted_foreground).child(now))
            })
            .when(group.group.fixed.as_deref().is_some_and(|f| !f.is_empty()), |this| {
                let group_name = name.clone();
                this.child(Tag::info().small().child(SharedString::from(t!("proxies.fixed")))).child(
                    div().id(("group-unfix-wrap", gi)).on_click(|_, _, cx| cx.stop_propagation()).child(
                        Button::new(("unfix", gi))
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .label(SharedString::from(t!("proxies.unfix")))
                            .on_click(move |_, _, cx| unfix(&group_name, cx)),
                    ),
                )
            })
            .child(div().flex_1())
            .child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(SharedString::from(count)))
            .child(
                // 组头操作按钮不向上冒泡，避免误触发折叠/展开
                h_flex()
                    .id(("group-actions", gi))
                    .gap_2()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new(("sort", gi))
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::from(sort_icon(sort)))
                            .selected(sort != SortMode::Default)
                            .tooltip(SharedString::from(t!(format!("proxies.sort_{}", sort.as_str()))))
                            .on_click(listener(|this, name, _, cx| this.cycle_sort(name, cx))),
                    )
                    .child(
                        Button::new(("filter", gi))
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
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
                            .when(group.group.now.is_some(), |this| this.cursor_pointer())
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
                            .when(!testing, |this| this.cursor_pointer())
                            .on_click(cx.listener(move |this, _, _, cx| this.test_group(group_name.clone(), cx)))
                    }),
            )
            .on_click(listener(|this, name, _, cx| this.toggle_group(name, cx)))
    }

    fn columns(&self, window: &Window, cx: &App) -> u16 {
        let ui = &models::settings(cx).ui;
        if ui.proxy_columns > 0 {
            return u16::from(ui.proxy_columns).min(MAX_COLUMNS);
        }
        auto_columns(NODE_MIN_WIDTH, MAX_COLUMNS, window, cx)
    }

    fn render_chain_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (_, saved) = self.saved_chain(cx);
        let draft = &self.chain_draft;
        let applying = self.applying_chain.is_some();
        let modified = *draft != saved;
        let can_apply = !applying && modified && (draft.is_empty() || draft.len() >= 2);
        let proxies = &app::models(cx).proxies.read(cx).get().proxies;
        let has_provider_non_entry =
            draft.iter().skip(1).any(|name| proxies.get(name).is_some_and(|p| p.provider_name.is_some()));

        let status = if saved.len() >= 2 && !modified {
            Tag::success().small().child(SharedString::from(t!("proxies.chain.active"))).into_any_element()
        } else if modified {
            Tag::warning().small().child(SharedString::from(t!("proxies.chain.unsaved"))).into_any_element()
        } else {
            Tag::secondary().small().child(SharedString::from(t!("proxies.chain.inactive"))).into_any_element()
        };

        let hops = if draft.is_empty() {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(t!("proxies.chain.empty_hint")))
                .into_any_element()
        } else {
            let len = draft.len();
            let mut row = h_flex().flex_wrap().items_center().gap_2();
            for (ix, name) in draft.iter().enumerate() {
                if ix > 0 {
                    row = row.child(Icon::from(Lucide::ArrowRight).xsmall().text_color(theme.muted_foreground));
                }
                let role = chain_role_label(ix, len);
                let is_exit = len >= 2 && ix + 1 == len;
                let role_tag = if ix == 0 {
                    Tag::info().xsmall().child(role)
                } else if is_exit {
                    Tag::success().xsmall().child(role)
                } else {
                    Tag::secondary().xsmall().child(role)
                };
                let chip = h_flex()
                    .id(("chain-hop", ix))
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(role_tag)
                    .child(div().text_xs().font_medium().child(name.clone()))
                    .child(
                        Button::new(("chain-left", ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::ChevronLeft))
                            .disabled(applying || ix == 0)
                            .when(!applying && ix > 0, |this| this.cursor_pointer())
                            .on_click(cx.listener(move |this, _, _, cx| this.move_chain_node(ix, -1, cx))),
                    )
                    .child(
                        Button::new(("chain-right", ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::ChevronRight))
                            .disabled(applying || ix + 1 == len)
                            .when(!applying && ix + 1 < len, |this| this.cursor_pointer())
                            .on_click(cx.listener(move |this, _, _, cx| this.move_chain_node(ix, 1, cx))),
                    )
                    .child(
                        Button::new(("chain-remove", ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::X))
                            .disabled(applying)
                            .when(!applying, |this| this.cursor_pointer())
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_chain_node(ix, cx))),
                    );
                row = row.child(chip);
            }
            if len == 1 {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(t!("proxies.chain.need_exit"))),
                );
            }
            row.into_any_element()
        };

        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.25))
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(div().text_sm().font_semibold().child(SharedString::from(t!("proxies.chain.title"))))
                            .child(status)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(t!("proxies.chain.desc"))),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(!saved.is_empty(), |this| {
                                this.child(
                                    Button::new("chain-disable")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::from(Lucide::Trash))
                                        .label(SharedString::from(t!("proxies.chain.disable")))
                                        .disabled(applying)
                                        .when(!applying, |this| this.cursor_pointer())
                                        .on_click(cx.listener(|this, _, _, cx| this.apply_chain(Vec::new(), cx))),
                                )
                            })
                            .when(modified, |this| {
                                this.child(
                                    Button::new("chain-reset")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::from(Lucide::RotateCcw))
                                        .label(SharedString::from(t!("proxies.chain.reset")))
                                        .disabled(applying)
                                        .when(!applying, |this| this.cursor_pointer())
                                        .on_click(cx.listener(|this, _, _, cx| this.reset_chain(cx))),
                                )
                            })
                            .child({
                                let next = draft.clone();
                                Button::new("chain-apply")
                                    .xsmall()
                                    .primary()
                                    .icon(Icon::from(Lucide::Check))
                                    .label(SharedString::from(t!("proxies.chain.apply")))
                                    .loading(applying)
                                    .disabled(!can_apply)
                                    .when(can_apply, |this| this.cursor_pointer())
                                    .on_click(cx.listener(move |this, _, _, cx| this.apply_chain(next.clone(), cx)))
                            })
                            .child(
                                Button::new("chain-close")
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::from(Lucide::X))
                                    .tooltip(SharedString::from(t!("common.close")))
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_chain(cx))),
                            ),
                    ),
            )
            .child(hops)
            .when(has_provider_non_entry, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(SharedString::from(t!("proxies.chain.provider_warn"))),
                )
            })
            .relative()
            .with_animation(
                "chain-panel-enter",
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_cubic),
                |this, delta| this.opacity(delta).top(px(-6.0 * (1.0 - delta))),
            )
    }

    fn render_pool_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (_, saved) = self.saved_pool(cx);
        let draft = &self.pool_draft;
        let applying = self.applying_pool.is_some();
        let modified = *draft != saved;
        let can_apply = !applying && modified && (draft.nodes.is_empty() || draft.nodes.len() >= 2);
        let proxies = &app::models(cx).proxies.read(cx).get().proxies;
        let has_provider_node =
            draft.nodes.iter().any(|name| proxies.get(name).is_some_and(|p| p.provider_name.is_some()));

        let status = if saved.is_active() && !modified {
            Tag::success().small().child(SharedString::from(t!("proxies.pool.active"))).into_any_element()
        } else if modified {
            Tag::warning().small().child(SharedString::from(t!("proxies.pool.unsaved"))).into_any_element()
        } else {
            Tag::secondary().small().child(SharedString::from(t!("proxies.pool.inactive"))).into_any_element()
        };

        let mode_buttons = ProxyPoolMode::ALL.iter().enumerate().map(|(ix, &mode)| {
            Button::new(("pool-mode", ix))
                .disabled(applying)
                .when(!applying, |this| this.cursor_pointer())
                .label(SharedString::from(t!(format!("proxies.pool.mode.{}", mode.as_str()))))
                .selected(draft.mode == mode)
        });
        let strategy_buttons = LoadBalanceStrategy::ALL.iter().enumerate().map(|(ix, &strategy)| {
            Button::new(("pool-strategy", ix))
                .disabled(applying)
                .when(!applying, |this| this.cursor_pointer())
                .label(SharedString::from(t!(format!("proxies.pool.strategy.{}", strategy.as_str()))))
                .selected(draft.strategy == strategy)
        });

        let controls = h_flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(t!("proxies.pool.mode_label"))),
                    )
                    .child(
                        ButtonGroup::new("pool-mode-group")
                            .outline()
                            .compact()
                            .xsmall()
                            .children(mode_buttons)
                            .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                                if let Some(&ix) = selected.first()
                                    && let Some(&mode) = ProxyPoolMode::ALL.get(ix)
                                {
                                    this.set_pool_mode(mode, cx);
                                }
                            })),
                    ),
            )
            .when(draft.mode == ProxyPoolMode::LoadBalance, |this| {
                this.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(t!("proxies.pool.strategy_label"))),
                        )
                        .child(
                            ButtonGroup::new("pool-strategy-group")
                                .outline()
                                .compact()
                                .xsmall()
                                .children(strategy_buttons)
                                .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                                    if let Some(&ix) = selected.first()
                                        && let Some(&strategy) = LoadBalanceStrategy::ALL.get(ix)
                                    {
                                        this.set_pool_strategy(strategy, cx);
                                    }
                                })),
                        ),
                )
            });

        let nodes_row = if draft.nodes.is_empty() {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(t!("proxies.pool.empty_hint")))
                .into_any_element()
        } else {
            let len = draft.nodes.len();
            let mut row = h_flex().flex_wrap().items_center().gap_2();
            for (ix, name) in draft.nodes.iter().enumerate() {
                let chip = h_flex()
                    .id(("pool-node", ix))
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(Tag::info().xsmall().child(format!("#{}", ix + 1)))
                    .child(div().text_xs().font_medium().child(name.clone()))
                    .when(draft.mode == ProxyPoolMode::Fallback, |this| {
                        this.child(
                            Button::new(("pool-left", ix))
                                .xsmall()
                                .ghost()
                                .icon(Icon::from(Lucide::ChevronLeft))
                                .disabled(applying || ix == 0)
                                .when(!applying && ix > 0, |this| this.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| this.move_pool_node(ix, -1, cx))),
                        )
                        .child(
                            Button::new(("pool-right", ix))
                                .xsmall()
                                .ghost()
                                .icon(Icon::from(Lucide::ChevronRight))
                                .disabled(applying || ix + 1 == len)
                                .when(!applying && ix + 1 < len, |this| this.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| this.move_pool_node(ix, 1, cx))),
                        )
                    })
                    .child(
                        Button::new(("pool-remove", ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::X))
                            .disabled(applying)
                            .when(!applying, |this| this.cursor_pointer())
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_pool_node(ix, cx))),
                    );
                row = row.child(chip);
            }
            if len == 1 {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(t!("proxies.pool.need_more"))),
                );
            }
            row.into_any_element()
        };

        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.25))
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(div().text_sm().font_semibold().child(SharedString::from(t!("proxies.pool.title"))))
                            .child(status)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(t!("proxies.pool.desc"))),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(saved.is_active(), |this| {
                                this.child(
                                    Button::new("pool-disable")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::from(Lucide::Trash))
                                        .label(SharedString::from(t!("proxies.pool.disable")))
                                        .disabled(applying)
                                        .when(!applying, |this| this.cursor_pointer())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let mut cleared = this.pool_draft.clone();
                                            cleared.nodes.clear();
                                            this.apply_pool(cleared, cx);
                                        })),
                                )
                            })
                            .when(modified, |this| {
                                this.child(
                                    Button::new("pool-reset")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::from(Lucide::RotateCcw))
                                        .label(SharedString::from(t!("proxies.pool.reset")))
                                        .disabled(applying)
                                        .when(!applying, |this| this.cursor_pointer())
                                        .on_click(cx.listener(|this, _, _, cx| this.reset_pool(cx))),
                                )
                            })
                            .child({
                                let next = draft.clone();
                                Button::new("pool-apply")
                                    .xsmall()
                                    .primary()
                                    .icon(Icon::from(Lucide::Check))
                                    .label(SharedString::from(t!("proxies.pool.apply")))
                                    .loading(applying)
                                    .disabled(!can_apply)
                                    .when(can_apply, |this| this.cursor_pointer())
                                    .on_click(cx.listener(move |this, _, _, cx| this.apply_pool(next.clone(), cx)))
                            })
                            .child(
                                Button::new("pool-close")
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::from(Lucide::X))
                                    .tooltip(SharedString::from(t!("common.close")))
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_pool(cx))),
                            ),
                    ),
            )
            .child(controls)
            .child(nodes_row)
            .when(has_provider_node, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(SharedString::from(t!("proxies.pool.provider_warn"))),
                )
            })
            .relative()
            .with_animation(
                "pool-panel-enter",
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_cubic),
                |this, delta| this.opacity(delta).top(px(-6.0 * (1.0 - delta))),
            )
    }

    fn render_node(
        &self,
        id: usize,
        group: &Arc<GroupView>,
        member: &Member,
        url: &str,
        delays: &DelayMap,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let name = member.name().to_owned();
        let selected = group.group.now.as_deref() == Some(name.as_str());
        let chain_pos = self.chain_open.then(|| self.chain_draft.iter().position(|n| n == &name)).flatten();
        let chainable = self.chain_open
            && match member {
                Member::Node(p) => !p.kind.is_builtin(),
                Member::Group(_) => chain_pos.is_some() || self.chain_draft.is_empty(),
                Member::Unresolved(_) => false,
            };
        let pool_pos = self.pool_open.then(|| self.pool_draft.nodes.iter().position(|n| n == &name)).flatten();
        let poolable = self.pool_open
            && name != PROXY_POOL_GROUP
            && match member {
                Member::Node(p) => !p.kind.is_builtin(),
                Member::Group(_) => true,
                Member::Unresolved(_) => false,
            };
        let picking = self.chain_open || self.pool_open;
        let selectable = !picking && group.group.kind.is_selectable() && !selected;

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
            if let Some(via) = &p.dialer_proxy {
                info.push_str(" · ");
                info.push_str(&t!("proxies.via", proxy = via));
            }
        }
        let delay = member.proxy().and_then(|p| delays.get(p, url));
        let picked = chain_pos.is_some() || pool_pos.is_some();
        let border = if picked {
            theme.info
        } else if selected {
            theme.primary
        } else {
            theme.border
        };

        let card = v_flex()
            .id(("node", id))
            .h(px(NODE_H))
            .px_2()
            .gap_1()
            .justify_center()
            .min_w_0()
            .rounded(theme.radius)
            .border_1()
            .border_color(border)
            .when(picked, |this| this.bg(theme.info.opacity(0.08)))
            .when(!picked && selected, |this| this.bg(theme.primary.opacity(0.08)))
            .when(chainable, |this| {
                let node = name.clone();
                this.cursor_pointer()
                    .hover(|style| style.bg(theme.list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_chain_node(node.clone(), cx)))
            })
            .when(poolable, |this| {
                let node = name.clone();
                this.cursor_pointer()
                    .hover(|style| style.bg(theme.list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_pool_node(node.clone(), cx)))
            })
            .when(selectable, |this| {
                let (group_name, node) = (group.name().to_owned(), name.clone());
                this.cursor_pointer()
                    .hover(|style| style.bg(theme.list_hover))
                    .on_click(move |_, _, cx| app::select_proxy(group_name.clone(), node.clone(), cx))
            });

        card.child(
            h_flex()
                .gap_1()
                .min_w_0()
                .child(div().flex_1().min_w_0().text_sm().truncate().child(name.clone()))
                .when_some(chain_pos, |this, pos| {
                    let len = self.chain_draft.len();
                    let label = chain_role_label(pos, len);
                    let tag = if pos == 0 {
                        Tag::info().xsmall().child(label)
                    } else if len >= 2 && pos + 1 == len {
                        Tag::success().xsmall().child(label)
                    } else {
                        Tag::secondary().xsmall().child(label)
                    };
                    this.child(tag)
                })
                .when_some(pool_pos, |this, pos| this.child(Tag::info().xsmall().child(format!("#{}", pos + 1)))),
        )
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
}

impl Render for ProxiesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let models = app::models(cx);
        let run = models.run.read(cx).get().clone();
        let mode = models.proxies.read(cx).get().mode;
        let running = run.core.is_running();

        let body = if !running {
            not_running(&run.core).into_any_element()
        } else if let Some((panel, _)) = &self.providers {
            panel.clone().into_any_element()
        } else if mode == TunnelMode::Direct {
            empty(Lucide::ArrowRight, t!("mode.direct"), Some(t!("proxies.direct").into())).into_any_element()
        } else {
            let columns = self.columns(window, cx);
            if self.dirty || columns != self.layout.columns {
                self.rebuild(columns, cx);
                self.load_icons(cx);
            }
            if self.layout.groups.is_empty() {
                empty(Lucide::Inbox, t!("proxies.empty"), None).into_any_element()
            } else {
                self.render_list(cx).into_any_element()
            }
        };

        let show_chain = running && self.chain_open && self.providers.is_none() && mode != TunnelMode::Direct;
        let show_pool = running && self.pool_open && self.providers.is_none() && mode != TunnelMode::Direct;
        v_flex()
            .size_full()
            .child(self.render_header(running, cx))
            .when(show_chain, |this| this.child(self.render_chain_panel(cx)))
            .when(show_pool, |this| this.child(self.render_pool_panel(cx)))
            .child(div().flex_1().min_h_0().child(body))
    }
}

fn sort_icon(sort: SortMode) -> Lucide {
    match sort {
        SortMode::Default => Lucide::ArrowUpDown,
        SortMode::Delay => Lucide::Timer,
        SortMode::Name => Lucide::ArrowDownAZ,
    }
}

fn chain_role_label(ix: usize, len: usize) -> SharedString {
    if ix == 0 {
        t!("proxies.chain.entry").into()
    } else if len >= 2 && ix + 1 == len {
        t!("proxies.chain.exit").into()
    } else {
        format!("#{}", ix + 1).into()
    }
}

/// 应用链式代理后，自动在当前模式的第一个可选组中切到出口节点，让链条立刻生效
fn select_exit_node(exit: &str, cx: &mut App) {
    let view = app::models(cx).proxies.read(cx).get().clone();
    let group_name = if view.mode == TunnelMode::Global {
        view.group(GLOBAL)
            .filter(|g| g.group.kind.is_selectable() && g.member(exit).is_some())
            .map(|g| g.name().to_owned())
    } else {
        view.visible_groups()
            .find(|g| g.group.kind.is_selectable() && g.member(exit).is_some())
            .map(|g| g.name().to_owned())
    };
    if let Some(group) = group_name {
        app::select_proxy(group, exit.to_owned(), cx);
    }
}

/// 应用集合代理后，自动在当前模式的对应可选组中切到“集合代理”，使其立即生效
fn select_pool_group(nodes: &[String], cx: &mut App) {
    let view = app::models(cx).proxies.read(cx).get().clone();
    let group_name = if view.mode == TunnelMode::Global {
        view.group(GLOBAL).filter(|g| g.group.kind.is_selectable()).map(|g| g.name().to_owned())
    } else {
        view.visible_groups()
            .find(|g| {
                g.group.kind.is_selectable()
                    && (g.member(PROXY_POOL_GROUP).is_some() || nodes.iter().any(|n| g.member(n).is_some()))
            })
            .or_else(|| view.visible_groups().find(|g| g.group.kind.is_selectable()))
            .map(|g| g.name().to_owned())
    };
    if let Some(group) = group_name {
        app::select_proxy(group, PROXY_POOL_GROUP.to_owned(), cx);
    }
}

/// 延迟徽标；点击重新测试这一个节点
pub(super) fn render_delay(
    id: usize,
    group: &str,
    name: &str,
    delay: Option<&DelayState>,
    cx: &App,
) -> impl IntoElement {
    let (group, name) = (group.to_owned(), name.to_owned());
    delay_badge(("delay", id), delay, cx, move |cx| {
        app::core(cx).proxies().test_proxy(Some(&group), &name, None).detach();
    })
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
