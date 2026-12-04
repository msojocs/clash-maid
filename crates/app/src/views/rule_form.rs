//! 可视化编辑中新增和修改规则的表单（docs/05-profiles.md §7.2）：类型、payload、目标和 no-resolve。
//! payload 按类型校验；目标从配置中的代理组、节点和内置策略中选，SUB-RULE 的目标是子规则。

use std::rc::Rc;

use cg_config::ConfigNames;
use cg_config::rule::{self, BUILTIN_TARGETS, NO_RESOLVE, Payload, RULE_TYPES, Rule, RuleError, RuleType};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectGroup, SelectState};
use gpui_kit::component::{IndexPath, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, px,
};
use rust_i18n::t;
use serde_yaml_ng::Value;

type Targets = SearchableVec<SelectGroup<SharedString>>;

/// 在 payload 输入框中按回车
pub struct Submit;

pub struct RuleForm {
    names: Rc<ConfigNames>,
    kind: Entity<SelectState<SearchableVec<&'static str>>>,
    payload: Entity<InputState>,
    rule_set: Entity<SelectState<SearchableVec<SharedString>>>,
    target: Entity<SelectState<Targets>>,
    no_resolve: bool,
    /// 修改已有规则时保留的其他参数
    params: Vec<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Submit> for RuleForm {}

impl RuleForm {
    pub fn new(names: Rc<ConfigNames>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let kinds = SearchableVec::new(RULE_TYPES.iter().map(|t| t.name).collect::<Vec<_>>());
        let kind = cx.new(|cx| SelectState::new(kinds, Some(IndexPath::new(0)), window, cx).searchable(true));
        let payload = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder(&RULE_TYPES[0])));
        let providers = names.rule_providers.iter().map(|n| SharedString::from(n.clone())).collect::<Vec<_>>();
        let first = (!providers.is_empty()).then(|| IndexPath::new(0));
        let rule_set = cx.new(|cx| SelectState::new(SearchableVec::new(providers), first, window, cx).searchable(true));
        let targets = targets(&names, false, None);
        let first = (!targets.is_empty()).then(IndexPath::default);
        let target = cx.new(|cx| SelectState::new(SearchableVec::new(targets), first, window, cx).searchable(true));
        let subscriptions = vec![
            cx.subscribe_in(&kind, window, |this, _, _: &SelectEvent<_>, window, cx| {
                this.kind_changed(None, window, cx)
            }),
            cx.subscribe(&payload, |_, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    cx.emit(Submit);
                }
            }),
        ];
        Self {
            names,
            kind,
            payload,
            rule_set,
            target,
            no_resolve: false,
            params: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    fn rule_type(&self, cx: &App) -> &'static RuleType {
        let name = self.kind.read(cx).selected_value().copied();
        name.and_then(rule::rule_type).unwrap_or(&RULE_TYPES[0])
    }

    /// 类型变化后更新 payload 的提示；目标在子规则和策略之间切换时换掉选项。`keep` 是要保留的目标。
    fn kind_changed(&mut self, keep: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.rule_type(cx);
        self.payload.update(cx, |state, cx| state.set_placeholder(placeholder(kind), window, cx));
        let sub_rule = kind.name == "SUB-RULE";
        let current = self.target.read(cx).selected_value().cloned();
        let keep = keep.map(SharedString::from).or(current);
        let items = targets(&self.names, sub_rule, keep.as_ref());
        let has = |name: &SharedString| items.iter().any(|g| g.items.contains(name));
        let selected = keep.filter(has).or_else(|| items.first().and_then(|g| g.items.first().cloned()));
        self.target.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(items), window, cx);
            match &selected {
                Some(name) => state.set_selected_value(name, window, cx),
                None => state.set_selected_index(None, window, cx),
            }
        });
        cx.notify();
    }

    /// 表单中的规则；不完整或格式不对时返回给用户看的错误
    pub fn value(&self, cx: &App) -> Result<Value, SharedString> {
        let kind = self.rule_type(cx);
        let payload = match kind.payload {
            Payload::None => String::new(),
            Payload::RuleSet => {
                let name = self.rule_set.read(cx).selected_value().cloned();
                name.ok_or_else(|| SharedString::from(t!("seq.rule_set_required")))?.to_string()
            }
            _ => self.payload.read(cx).value().trim().to_owned(),
        };
        rule::validate(kind, &payload).map_err(error_text)?;
        let target = self.target.read(cx).selected_value().cloned();
        let target = target.ok_or_else(|| SharedString::from(t!("seq.target_required")))?;
        let mut params = self.params.clone();
        if kind.no_resolve && self.no_resolve {
            params.push(NO_RESOLVE.to_owned());
        }
        let rule = Rule { kind: kind.name.to_owned(), payload, target: target.to_string(), params };
        Ok(Value::from(rule.to_string()))
    }

    /// 修改已有规则：填入表单。认不出的规则返回 false，只能编辑文本。
    pub fn load(&mut self, value: &Value, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(rule) = value.as_str().and_then(Rule::parse) else { return false };
        let Some(kind) = rule::rule_type(&rule.kind) else { return false };
        self.kind.update(cx, |state, cx| state.set_selected_value(&kind.name, window, cx));
        self.kind_changed(Some(&rule.target), window, cx);
        if kind.payload == Payload::RuleSet {
            let name = SharedString::from(rule.payload.clone());
            self.rule_set.update(cx, |state, cx| state.set_selected_value(&name, window, cx));
        } else {
            self.payload.update(cx, |state, cx| state.set_value(rule.payload.clone(), window, cx));
        }
        self.no_resolve = rule.no_resolve();
        self.params = rule.params.into_iter().filter(|p| p != NO_RESOLVE).collect();
        true
    }

    /// 添加之后清空 payload，类型和目标保留，方便连续添加
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.payload.update(cx, |state, cx| state.set_value("", window, cx));
        self.params.clear();
        cx.notify();
    }
}

impl Render for RuleForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.rule_type(cx);
        let payload = match kind.payload {
            Payload::RuleSet => Select::new(&self.rule_set)
                .small()
                .cursor_pointer()
                .placeholder(SharedString::from(t!("seq.rule_set_placeholder")))
                .into_any_element(),
            _ => Input::new(&self.payload).small().disabled(kind.payload == Payload::None).into_any_element(),
        };
        h_flex()
            .gap_2()
            .child(
                div().w(px(200.)).flex_none().child(Select::new(&self.kind).id("rule-kind").small().cursor_pointer()),
            )
            .child(div().flex_1().min_w_0().child(payload))
            .child(
                div().w(px(200.)).flex_none().child(
                    Select::new(&self.target)
                        .id("rule-target")
                        .small()
                        .cursor_pointer()
                        .placeholder(SharedString::from(t!("seq.target_placeholder"))),
                ),
            )
            .when(kind.no_resolve, |this| {
                this.child(
                    Checkbox::new("no-resolve").cursor_pointer().label(NO_RESOLVE).checked(self.no_resolve).on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            this.no_resolve = *checked;
                            cx.notify();
                        }),
                    ),
                )
            })
    }
}

/// 子规则只能用 SUB-RULE 指向；`keep` 不在配置中时放进“其他”
fn targets(names: &ConfigNames, sub_rule: bool, keep: Option<&SharedString>) -> Vec<SelectGroup<SharedString>> {
    let group = |key: &str, items: &[String]| {
        SelectGroup::new(SharedString::from(t!(key))).items(items.iter().map(|n| SharedString::from(n.clone())))
    };
    let mut groups = if sub_rule {
        vec![group("seq.target_group.sub_rules", &names.sub_rules)]
    } else {
        let builtin = BUILTIN_TARGETS.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        vec![
            group("seq.target_group.groups", &names.groups),
            group("seq.target_group.proxies", &names.proxies),
            group("seq.target_group.builtin", &builtin),
        ]
    };
    if let Some(keep) = keep
        && !groups.iter().any(|g| g.items.contains(keep))
    {
        groups.push(SelectGroup::new(SharedString::from(t!("seq.target_group.other"))).item(keep.clone()));
    }
    groups.retain(|g| !g.items.is_empty());
    groups
}

fn placeholder(kind: &RuleType) -> SharedString {
    let example = match kind.name {
        "DOMAIN" | "DOMAIN-SUFFIX" => "example.com",
        "DOMAIN-KEYWORD" => "example",
        "DOMAIN-WILDCARD" => "*.example.com",
        "DOMAIN-REGEX" | "PROCESS-PATH-REGEX" | "PROCESS-NAME-REGEX" => "^.*\\.example\\.com$",
        "GEOSITE" => "cn",
        "GEOIP" | "SRC-GEOIP" => "CN",
        "IP-CIDR6" => "2001:db8::/32",
        "IN-TYPE" => "SOCKS5",
        "PROCESS-PATH" | "PROCESS-PATH-WILDCARD" => "/usr/bin/curl",
        "PROCESS-NAME" | "PROCESS-NAME-WILDCARD" => "curl",
        "SUB-RULE" => "(NETWORK,tcp)",
        _ => match kind.payload {
            Payload::Cidr => "10.0.0.0/8",
            Payload::Asn => "13335",
            Payload::Port => "80/443/8000-9000",
            Payload::Uid => "1000",
            Payload::Dscp => "46",
            Payload::Network => "tcp",
            Payload::Logic => "((DOMAIN,example.com),(NETWORK,udp))",
            Payload::None => return t!("seq.no_payload").into(),
            Payload::Text | Payload::RuleSet => "",
        },
    };
    example.into()
}

fn error_text(error: RuleError) -> SharedString {
    let key = match error {
        RuleError::Empty => "empty",
        RuleError::Comma => "comma",
        RuleError::Cidr => "cidr",
        RuleError::Asn => "asn",
        RuleError::Port => "port",
        RuleError::Uid => "uid",
        RuleError::Dscp => "dscp",
        RuleError::Network => "network",
        RuleError::Logic => "logic",
    };
    t!(format!("seq.rule_error.{key}")).into()
}
