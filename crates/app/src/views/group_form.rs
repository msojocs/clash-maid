//! 可视化编辑中新增和修改代理组的表单（docs/05-profiles.md §7.2）：类型、名称、成员（节点、组、
//! proxy-provider）、筛选和健康检查等常用字段。修改已有组时，表单之外的字段原样保留。

use std::rc::Rc;

use cm_config::ConfigNames;
use cm_config::rule::BUILTIN_TARGETS;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState, ComboboxTriggerContext};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectGroup, SelectState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use rust_i18n::t;
use serde_yaml_ng::{Mapping, Value};

use super::rule_form::Submit;
use super::seq_editor::DragPreview;

const GROUP_TYPES: &[&str] = &["select", "url-test", "fallback", "load-balance", "relay"];
const STRATEGIES: &[&str] = &["consistent-hashing", "round-robin", "sticky-sessions"];
/// 有这些字段时，不选成员也可以
pub const INCLUDE_ALL: &[&str] = &["include-all", "include-all-proxies", "include-all-providers"];
const ROW_HEIGHT: f32 = 32.;
const MEMBERS_HEIGHT: f32 = 64.;
/// 卡片内边距、基本行、成员区、高级选项折叠栏和底部操作栏的大致高度
const BASE_HEIGHT: f32 = 220.;

type Targets = SearchableVec<SelectGroup<SharedString>>;
type Choices = SelectState<SearchableVec<&'static str>>;

/// 拖动中的成员
#[derive(Clone)]
struct DraggedMember {
    ix: usize,
    name: SharedString,
}

pub struct GroupForm {
    names: Rc<ConfigNames>,
    /// 前置和后置中的组，保存前也可以作为成员
    added: Vec<String>,
    kind: Entity<Choices>,
    name: Entity<InputState>,
    icon: Entity<InputState>,
    hidden: bool,
    members: Vec<SharedString>,
    member_picker: Entity<ComboboxState<Targets>>,
    providers: Vec<SharedString>,
    provider_picker: Entity<ComboboxState<Targets>>,
    filter: Entity<InputState>,
    exclude_filter: Entity<InputState>,
    url: Entity<InputState>,
    interval: Entity<InputState>,
    tolerance: Entity<InputState>,
    strategy: Entity<Choices>,
    lazy: bool,
    /// 是否展开高级选项（过滤、图标、隐藏、测速等）
    advanced: bool,
    /// 修改已有组时的原内容
    base: Mapping,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Submit> for GroupForm {}

impl GroupForm {
    pub fn new(names: Rc<ConfigNames>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let select = |items: &'static [&'static str], window: &mut Window, cx: &mut App| {
            cx.new(|cx| SelectState::new(SearchableVec::new(items.to_vec()), Some(IndexPath::new(0)), window, cx))
        };
        let kind = select(GROUP_TYPES, window, cx);
        let strategy = select(STRATEGIES, window, cx);
        let input = |placeholder: &str, window: &mut Window, cx: &mut App| {
            let placeholder = SharedString::from(placeholder.to_owned());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let optional = t!("seq.group.optional");
        let name = input(&t!("seq.group.name"), window, cx);
        let icon = input(&optional, window, cx);
        let filter = input(&t!("seq.group.regex"), window, cx);
        let exclude_filter = input(&t!("seq.group.regex"), window, cx);
        let url = input(&optional, window, cx);
        let interval = input(&optional, window, cx);
        let tolerance = input(&optional, window, cx);
        let picker = |window: &mut Window, cx: &mut App| {
            cx.new(|cx| {
                ComboboxState::new(Targets::new(Vec::new()), Vec::new(), window, cx).multiple(true).searchable(true)
            })
        };
        let member_picker = picker(window, cx);
        let provider_picker = picker(window, cx);
        let mut subscriptions = vec![
            cx.subscribe(&member_picker, |this, _, event: &ComboboxEvent<Targets>, cx| {
                if let ComboboxEvent::Change(values) = event {
                    merge_selection(&mut this.members, values);
                    cx.notify();
                }
            }),
            cx.subscribe(&provider_picker, |this, _, event: &ComboboxEvent<Targets>, cx| {
                if let ComboboxEvent::Change(values) = event {
                    merge_selection(&mut this.providers, values);
                    cx.notify();
                }
            }),
            cx.observe(&kind, |_, _, cx| cx.notify()),
        ];
        for input in [&name, &icon, &filter, &exclude_filter, &url, &interval, &tolerance] {
            subscriptions.push(cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    cx.emit(Submit);
                }
            }));
        }
        let mut this = Self {
            names,
            added: Vec::new(),
            kind,
            name,
            icon,
            hidden: false,
            members: Vec::new(),
            member_picker,
            providers: Vec::new(),
            provider_picker,
            filter,
            exclude_filter,
            url,
            interval,
            tolerance,
            strategy,
            lazy: true,
            advanced: false,
            base: Mapping::new(),
            _subscriptions: subscriptions,
        };
        this.refresh_pickers(window, cx);
        this
    }

    fn group_type(&self, cx: &App) -> &'static str {
        self.kind.read(cx).selected_value().copied().unwrap_or(GROUP_TYPES[0])
    }

    /// 自动选择节点的类型才有健康检查
    fn auto(kind: &str) -> bool {
        !matches!(kind, "select" | "relay")
    }

    /// 表单的大致高度，列表相应变矮
    pub fn height(&self, cx: &App) -> f32 {
        if !self.advanced {
            return BASE_HEIGHT;
        }
        let extra = ROW_HEIGHT * 2. + 18.;
        if Self::auto(self.group_type(cx)) { BASE_HEIGHT + extra + ROW_HEIGHT + 8. } else { BASE_HEIGHT + extra }
    }

    /// 高级选项中是否有非默认配置
    fn has_advanced(&self, cx: &App) -> bool {
        let filled = |state: &Entity<InputState>| !state.read(cx).value().trim().is_empty();
        let kind = self.group_type(cx);
        let auto = Self::auto(kind)
            && (filled(&self.url)
                || filled(&self.interval)
                || (kind == "url-test" && filled(&self.tolerance))
                || (kind == "load-balance" && self.strategy.read(cx).selected_value().copied() != Some(STRATEGIES[0]))
                || !self.lazy);
        self.hidden || filled(&self.icon) || filled(&self.filter) || filled(&self.exclude_filter) || auto
    }

    /// 前置和后置中的组变化后更新成员的选项
    pub fn set_added(&mut self, added: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.added != added {
            self.added = added;
            self.refresh_pickers(window, cx);
        }
    }

    /// 选项按配置中的名字分组；已选而配置中没有的放进“不在配置中”
    fn refresh_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names = &self.names;
        let added: Vec<String> = self.added.iter().filter(|n| !names.groups.contains(n)).cloned().collect();
        let builtin: Vec<String> = BUILTIN_TARGETS.iter().map(|n| n.to_string()).collect();
        let members = choices(
            &[
                ("seq.group.added_groups", &added),
                ("seq.target_group.groups", &names.groups),
                ("seq.target_group.proxies", &names.proxies),
                ("seq.target_group.builtin", &builtin),
            ],
            &self.members,
        );
        let providers = choices(&[("seq.group.providers", &names.proxy_providers)], &self.providers);
        for (picker, items, selected) in
            [(&self.member_picker, members, &self.members), (&self.provider_picker, providers, &self.providers)]
        {
            picker.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(items), window, cx);
                state.set_selected_values(selected, window, cx);
            });
        }
        cx.notify();
    }

    fn remove_member(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.members.remove(ix);
        let members = self.members.clone();
        self.member_picker.update(cx, |state, cx| state.set_selected_values(&members, window, cx));
        cx.notify();
    }

    fn remove_provider(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.providers.remove(ix);
        let providers = self.providers.clone();
        self.provider_picker.update(cx, |state, cx| state.set_selected_values(&providers, window, cx));
        cx.notify();
    }

    fn move_member(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from != to && from < self.members.len() {
            let name = self.members.remove(from);
            self.members.insert(to.min(self.members.len()), name);
            cx.notify();
        }
    }

    /// 表单中的组；不完整或格式不对时返回给用户看的错误
    pub fn value(&self, cx: &App) -> Result<Value, SharedString> {
        let text = |state: &Entity<InputState>| state.read(cx).value().trim().to_owned();
        let error = |key: &str| SharedString::from(t!(format!("seq.group.{key}")));
        let name = text(&self.name);
        if name.is_empty() {
            return Err(error("name_required"));
        }
        if BUILTIN_TARGETS.contains(&name.as_str()) {
            return Err(error("name_builtin"));
        }
        if self.members.iter().any(|m| **m == *name) {
            return Err(error("self_member"));
        }
        let include_all = INCLUDE_ALL.iter().any(|key| self.base.get(*key).and_then(Value::as_bool) == Some(true));
        if self.members.is_empty() && self.providers.is_empty() && !include_all {
            return Err(error("members_required"));
        }
        let kind = self.group_type(cx);
        let list = |names: &[SharedString]| {
            (!names.is_empty()).then(|| Value::Sequence(names.iter().map(|n| Value::from(n.to_string())).collect()))
        };
        let optional = |value: String| (!value.is_empty()).then(|| Value::from(value));

        let mut out = self.base.clone();
        set(&mut out, "name", Some(Value::from(name)));
        set(&mut out, "type", Some(Value::from(kind)));
        set(&mut out, "proxies", list(&self.members));
        set(&mut out, "use", list(&self.providers));
        if Self::auto(kind) {
            let url = text(&self.url);
            if !(url.is_empty() || url.starts_with("http://") || url.starts_with("https://")) {
                return Err(error("url_invalid"));
            }
            set(&mut out, "url", optional(url));
            set(&mut out, "interval", number(&text(&self.interval)).map_err(|_| error("interval_invalid"))?);
            if kind == "url-test" {
                set(&mut out, "tolerance", number(&text(&self.tolerance)).map_err(|_| error("tolerance_invalid"))?);
            }
            // lazy 默认为 true
            set(&mut out, "lazy", (!self.lazy).then_some(Value::Bool(false)));
            if kind == "load-balance" {
                let strategy = self.strategy.read(cx).selected_value().copied().unwrap_or(STRATEGIES[0]);
                set(&mut out, "strategy", Some(Value::from(strategy)));
            }
        }
        set(&mut out, "filter", optional(text(&self.filter)));
        set(&mut out, "exclude-filter", optional(text(&self.exclude_filter)));
        set(&mut out, "hidden", self.hidden.then_some(Value::Bool(true)));
        set(&mut out, "icon", optional(text(&self.icon)));
        Ok(Value::Mapping(out))
    }

    /// 修改已有组：填入表单。类型或字段认不出时返回 false，只能编辑文本。
    pub fn load(&mut self, value: &Value, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(map) = value.as_mapping() else { return false };
        let str_of = |key: &str| map.get(key).and_then(Value::as_str);
        let (Some(name), Some(kind)) = (str_of("name"), str_of("type")) else { return false };
        let Some(kind) = GROUP_TYPES.iter().find(|t| **t == kind) else { return false };
        let strategy = match str_of("strategy") {
            Some(s) => match STRATEGIES.iter().find(|t| **t == s) {
                Some(s) => *s,
                None => return false,
            },
            None => STRATEGIES[0],
        };
        let (Some(members), Some(providers)) = (names_of(map.get("proxies")), names_of(map.get("use"))) else {
            return false;
        };
        let scalar = |key: &str| match map.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        self.kind.update(cx, |state, cx| state.set_selected_value(kind, window, cx));
        self.strategy.update(cx, |state, cx| state.set_selected_value(&strategy, window, cx));
        for (state, key) in [
            (&self.icon, "icon"),
            (&self.filter, "filter"),
            (&self.exclude_filter, "exclude-filter"),
            (&self.url, "url"),
            (&self.interval, "interval"),
            (&self.tolerance, "tolerance"),
        ] {
            let value = scalar(key);
            state.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        let name = name.to_owned();
        self.name.update(cx, |state, cx| state.set_value(name, window, cx));
        self.hidden = map.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        self.lazy = map.get("lazy").and_then(Value::as_bool).unwrap_or(true);
        self.members = members;
        self.providers = providers;
        self.base = map.clone();
        self.advanced = self.has_advanced(cx);
        self.refresh_pickers(window, cx);
        true
    }

    /// 添加之后清空，类型保留，方便连续添加
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for state in
            [&self.name, &self.icon, &self.filter, &self.exclude_filter, &self.url, &self.interval, &self.tolerance]
        {
            state.update(cx, |state, cx| state.set_value("", window, cx));
        }
        self.hidden = false;
        self.lazy = true;
        self.advanced = false;
        self.members.clear();
        self.providers.clear();
        self.base = Mapping::new();
        self.refresh_pickers(window, cx);
    }

    fn render_members(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let chip = |id: (&'static str, usize), icon: Option<Lucide>, name: &SharedString| {
            h_flex()
                .id(id)
                .h(px(24.))
                .pl_2()
                .gap_1()
                .text_xs()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius)
                .when_some(icon, |this, icon| this.child(Icon::from(icon).xsmall().text_color(theme.muted_foreground)))
                .child(name.clone())
        };
        let members = self.members.iter().enumerate().map(|(ix, name)| {
            let dragged = DraggedMember { ix, name: name.clone() };
            chip(("group-member", ix), None, name)
                .cursor_grab()
                .child(
                    remove_button(("group-member-remove", ix))
                        .on_click(cx.listener(move |this, _, window, cx| this.remove_member(ix, window, cx))),
                )
                .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| DragPreview(dragged.name.clone())))
                .drag_over::<DraggedMember>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                .on_drop(cx.listener(move |this, dragged: &DraggedMember, _, cx| this.move_member(dragged.ix, ix, cx)))
        });
        let providers = self.providers.iter().enumerate().map(|(ix, name)| {
            chip(("group-provider", ix), Some(Lucide::Package), name).child(
                remove_button(("group-provider-remove", ix))
                    .on_click(cx.listener(move |this, _, window, cx| this.remove_provider(ix, window, cx))),
            )
        });
        let empty = self.members.is_empty() && self.providers.is_empty();
        div()
            .id("group-members")
            .h(px(MEMBERS_HEIGHT))
            .p_1()
            .flex()
            .flex_wrap()
            .content_start()
            .gap_1()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_y_scroll()
            .when(empty, |this| {
                this.px_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(t!("seq.group.no_members")))
            })
            .children(members)
            .children(providers)
    }
}

impl Render for GroupForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.group_type(cx);
        let auto = Self::auto(kind);
        let has_advanced = self.has_advanced(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let fg = theme.foreground;
        let key = |key: &'static str| div().text_xs().text_color(muted).child(key);
        let trigger = |label: SharedString| {
            move |trigger: &ComboboxTriggerContext<'_, Targets>, _: &mut Window, _: &mut App| {
                let n = trigger.selection().len();
                h_flex()
                    .gap_1()
                    .child(Icon::from(Lucide::Plus).xsmall())
                    .child(label.clone())
                    .when(n > 0, |this| this.child(format!("({n})")))
            }
        };

        // 第一块：基本标识（类型 + 组名）
        let basic = h_flex()
            .gap_2()
            .child(
                div().w(px(150.)).flex_none().child(Select::new(&self.kind).id("group-kind").small().cursor_pointer()),
            )
            .child(div().flex_1().min_w_0().child(Input::new(&self.name).small()));

        // 第二块：成员（标题 + 选择器紧贴成员列表）
        let total = self.members.len() + self.providers.len();
        let members_title: SharedString = if total > 0 {
            format!("{} · {total}", t!("seq.group.members_label")).into()
        } else {
            t!("seq.group.members_label").into()
        };
        let members_header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(div().text_xs().font_semibold().text_color(muted).child(members_title))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().w(px(160.)).flex_none().child(
                            Combobox::new(&self.member_picker)
                                .small()
                                .cursor_pointer()
                                .menu_width(px(280.))
                                .search_placeholder(SharedString::from(t!("seq.group.search")))
                                .render_trigger(trigger(t!("seq.group.members").into())),
                        ),
                    )
                    .child(
                        div().w(px(160.)).flex_none().child(
                            Combobox::new(&self.provider_picker)
                                .small()
                                .cursor_pointer()
                                .menu_width(px(240.))
                                .search_placeholder(SharedString::from(t!("seq.group.search")))
                                .render_trigger(trigger("proxy-provider".into())),
                        ),
                    ),
            );
        let members = v_flex().gap_1().child(members_header).child(self.render_members(cx));

        // 第三块：可折叠的高级选项（过滤、图标、隐藏、健康检查 / 负载均衡）
        let chevron = if self.advanced { Lucide::ChevronDown } else { Lucide::ChevronRight };
        let hint_key = if auto { "seq.group.advanced_hint_auto" } else { "seq.group.advanced_hint" };
        let advanced_toggle = h_flex()
            .id("group-advanced-toggle")
            .gap_1()
            .items_center()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.advanced = !this.advanced;
                cx.notify();
            }))
            .child(Icon::from(chevron).xsmall().text_color(muted))
            .child(div().text_xs().font_medium().text_color(fg).child(SharedString::from(t!("seq.group.advanced"))))
            .child(div().text_xs().text_color(muted).child(SharedString::from(format!("· {}", t!(hint_key)))))
            .when(has_advanced && !self.advanced, |this| {
                this.child(Tag::secondary().xsmall().child(SharedString::from(t!("seq.group.configured"))))
            });

        let advanced_body = self.advanced.then(|| {
            let filters = h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().child(Input::new(&self.filter).small().prefix(key("filter"))))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.exclude_filter).small().prefix(key("exclude-filter"))),
                );
            let appearance = h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_w_0().child(Input::new(&self.icon).small().prefix(key("icon"))))
                .child(
                    Checkbox::new("group-hidden")
                        .cursor_pointer()
                        .label(SharedString::from(t!("seq.group.hidden")))
                        .checked(self.hidden)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.hidden = *checked;
                            cx.notify();
                        })),
                );
            let health = auto.then(|| {
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.url).small().prefix(key("url"))))
                    .child(Input::new(&self.interval).small().prefix(key("interval")).suffix(key("s")).w(px(140.)))
                    .when(kind == "url-test", |this| {
                        this.child(
                            Input::new(&self.tolerance).small().prefix(key("tolerance")).suffix(key("ms")).w(px(150.)),
                        )
                    })
                    .when(kind == "load-balance", |this| {
                        this.child(
                            div()
                                .w(px(170.))
                                .flex_none()
                                .child(Select::new(&self.strategy).id("group-strategy").small().cursor_pointer()),
                        )
                    })
                    .child(Checkbox::new("group-lazy").cursor_pointer().label("lazy").checked(self.lazy).on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            this.lazy = *checked;
                            cx.notify();
                        }),
                    ))
            });
            v_flex().gap_2().pt_2().border_t_1().border_color(border).child(filters).child(appearance).children(health)
        });

        v_flex().gap_2().child(basic).child(members).child(advanced_toggle).children(advanced_body)
    }
}

fn remove_button(id: (&'static str, usize)) -> Button {
    Button::new(id).xsmall().ghost().cursor_pointer().icon(Icon::from(Lucide::X))
}

/// 选项分组；`selected` 中不在任何分组里的放进“不在配置中”
fn choices(groups: &[(&str, &Vec<String>)], selected: &[SharedString]) -> Vec<SelectGroup<SharedString>> {
    let mut items: Vec<SelectGroup<SharedString>> = groups
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(key, names)| {
            SelectGroup::new(SharedString::from(t!(*key))).items(names.iter().map(|n| SharedString::from(n.clone())))
        })
        .collect();
    let other: Vec<SharedString> =
        selected.iter().filter(|s| !items.iter().any(|g| g.items.contains(s))).cloned().collect();
    if !other.is_empty() {
        items.push(SelectGroup::new(SharedString::from(t!("seq.target_group.other"))).items(other));
    }
    items
}

/// 选择框中的新选择：保留原有顺序，去掉取消的，新选的放在最后
fn merge_selection(current: &mut Vec<SharedString>, selected: &[SharedString]) {
    current.retain(|name| selected.contains(name));
    for name in selected {
        if !current.contains(name) {
            current.push(name.clone());
        }
    }
}

/// `proxies`、`use` 的名字列表；不是字符串列表时返回 None
fn names_of(value: Option<&Value>) -> Option<Vec<SharedString>> {
    match value {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Sequence(items)) => {
            items.iter().map(|item| item.as_str().map(|s| SharedString::from(s.to_owned()))).collect()
        }
        Some(_) => None,
    }
}

/// 空的输入表示不写这个字段
fn number(text: &str) -> Result<Option<Value>, std::num::ParseIntError> {
    if text.is_empty() { Ok(None) } else { text.parse::<u64>().map(|n| Some(Value::from(n))) }
}

/// 写入或去掉一个字段，已有的字段保持原来的位置
fn set(map: &mut Mapping, key: &str, value: Option<Value>) {
    match value {
        Some(value) => {
            map.insert(Value::from(key), value);
        }
        None => {
            map.shift_remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_keeps_order() {
        let names = |list: &[&str]| list.iter().map(|s| SharedString::from(s.to_string())).collect::<Vec<_>>();
        let mut current = names(&["b", "a", "c"]);
        merge_selection(&mut current, &names(&["a", "c", "d", "b", "e"]));
        assert_eq!(current, names(&["b", "a", "c", "d", "e"]));
        merge_selection(&mut current, &names(&["e", "a"]));
        assert_eq!(current, names(&["a", "e"]));
    }

    #[test]
    fn member_lists() {
        let value = |text: &str| serde_yaml_ng::from_str::<Value>(text).unwrap();
        assert_eq!(names_of(None), Some(Vec::new()));
        assert_eq!(names_of(Some(&value("[a, b]"))).unwrap().len(), 2);
        assert_eq!(names_of(Some(&value("[a, 1]"))), None);
        assert_eq!(names_of(Some(&value("a"))), None);
        assert_eq!(number(""), Ok(None));
        assert_eq!(number("300"), Ok(Some(Value::from(300u64))));
        assert!(number("-1").is_err());
    }

    #[test]
    fn set_keeps_position() {
        let mut map: Mapping = serde_yaml_ng::from_str("{name: a, type: select, url: x, icon: i}").unwrap();
        set(&mut map, "type", Some(Value::from("fallback")));
        set(&mut map, "url", None);
        set(&mut map, "lazy", Some(Value::Bool(false)));
        let keys: Vec<_> = map.keys().filter_map(Value::as_str).collect();
        assert_eq!(keys, ["name", "type", "icon", "lazy"]);
        assert_eq!(map["type"], Value::from("fallback"));
    }
}
