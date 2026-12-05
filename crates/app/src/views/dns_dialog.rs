//! DNS 覆写的编辑对话框（docs/04-config.md §7）：编辑 dns.yaml 中的 `dns` 和 `hosts`，有表单和 YAML 两种视图。
//!
//! 表单中留空的字段不写入，沿用订阅自己的设置；表单之外的键原样保留。表单表示不了的内容（例如列表中有非字符串）
//! 只能在 YAML 中修改。

use cm_config::{DnsConfig, yaml};
use cm_core::settings::Timing;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Task, Window, div, px,
};
use rust_i18n::t;
use serde_yaml_ng::{Mapping, Value};

use super::common::RadialDialog;
use crate::app;

const DIALOG_WIDTH: f32 = 880.;
/// 内容区的高度随窗口变化，标题、提示和按钮大约占这么高
const CHROME: f32 = 280.;
const BODY_HEIGHT: (f32, f32) = (240., 640.);
const LIST_HEIGHT: f32 = 76.;
const LONG_LIST_HEIGHT: f32 = 128.;

const TOGGLE: &[&str] = &["true", "false"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// 留空 / true / false
    Toggle,
    Choice(&'static [&'static str]),
    Text,
    /// 每行一项
    List,
    /// 每行一条“键 = 值, 值”
    Map,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    General,
    Servers,
    FallbackFilter,
    Domains,
}

const GROUPS: [Group; 4] = [Group::General, Group::Servers, Group::FallbackFilter, Group::Domains];

impl Group {
    fn key(self) -> &'static str {
        match self {
            Group::General => "general",
            Group::Servers => "servers",
            Group::FallbackFilter => "fallback_filter",
            Group::Domains => "domains",
        }
    }
}

/// 表单中的字段：分组、在 dns.yaml 中的路径、类型
const FIELDS: &[(Group, &str, Kind)] = &[
    (Group::General, "dns.enable", Kind::Toggle),
    (Group::General, "dns.ipv6", Kind::Toggle),
    (Group::General, "dns.enhanced-mode", Kind::Choice(&["fake-ip", "redir-host", "normal"])),
    (Group::General, "dns.fake-ip-range", Kind::Text),
    (Group::General, "dns.fake-ip-filter-mode", Kind::Choice(&["blacklist", "whitelist", "rule"])),
    (Group::General, "dns.listen", Kind::Text),
    (Group::General, "dns.use-hosts", Kind::Toggle),
    (Group::General, "dns.use-system-hosts", Kind::Toggle),
    (Group::General, "dns.respect-rules", Kind::Toggle),
    (Group::General, "dns.prefer-h3", Kind::Toggle),
    (Group::General, "dns.direct-nameserver-follow-policy", Kind::Toggle),
    (Group::Servers, "dns.default-nameserver", Kind::List),
    (Group::Servers, "dns.nameserver", Kind::List),
    (Group::Servers, "dns.fallback", Kind::List),
    (Group::Servers, "dns.proxy-server-nameserver", Kind::List),
    (Group::Servers, "dns.direct-nameserver", Kind::List),
    (Group::FallbackFilter, "dns.fallback-filter.geoip", Kind::Toggle),
    (Group::FallbackFilter, "dns.fallback-filter.geoip-code", Kind::Text),
    (Group::FallbackFilter, "dns.fallback-filter.geosite", Kind::List),
    (Group::FallbackFilter, "dns.fallback-filter.ipcidr", Kind::List),
    (Group::FallbackFilter, "dns.fallback-filter.domain", Kind::List),
    (Group::Domains, "dns.fake-ip-filter", Kind::List),
    (Group::Domains, "dns.nameserver-policy", Kind::Map),
    (Group::Domains, "hosts", Kind::Map),
];

pub fn open(window: &mut Window, cx: &mut App) {
    let config = app::models(cx).dns.read(cx).get().clone();
    let radial = RadialDialog::new();
    let view = cx.new(|cx| DnsDialog::new(&config, radial.clone(), window, cx));
    window.open_dialog(cx, move |dialog, window, cx| {
        let view_ok = view.clone();
        radial
            .apply(dialog, DIALOG_WIDTH, window, cx)
            .title(SharedString::from(t!("dns.title")))
            .overlay_closable(false)
            // 编辑框之外按回车也是保存，不直接关闭
            .on_ok(move |_, window, cx| {
                view_ok.update(cx, |view, cx| view.save(window, cx));
                false
            })
            .child(view.clone())
    });
}

enum Control {
    Select(Entity<SelectState<SearchableVec<&'static str>>>),
    Input(Entity<InputState>),
    Editor(Entity<EditorState>),
}

/// 字段在表单中的内容
#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
    Choice(Option<&'static str>),
    Text(String),
}

struct DnsDialog {
    /// 与 FIELDS 一一对应
    controls: Vec<Control>,
    /// 表单从这里出发，保留表单之外的键。顶层是 `dns` 和 `hosts`。
    base: Mapping,
    editor: Entity<EditorState>,
    /// 当前是 YAML 视图
    yaml: bool,
    error: Option<SharedString>,
    saving: Option<Task<()>>,
    radial: RadialDialog,
}

impl DnsDialog {
    fn new(config: &DnsConfig, radial: RadialDialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let controls = FIELDS
            .iter()
            .map(|(_, key, kind)| match kind {
                Kind::Toggle | Kind::Choice(_) => {
                    let items = SearchableVec::new(options(*kind).to_vec());
                    Control::Select(cx.new(|cx| SelectState::new(items, None, window, cx)))
                }
                Kind::Text => Control::Input(cx.new(|cx| InputState::new(window, cx).placeholder(t!("dns.inherit")))),
                Kind::List | Kind::Map => Control::Editor(
                    cx.new(|cx| EditorState::new(window, cx).line_number(false).placeholder(placeholder(key))),
                ),
            })
            .collect();
        let editor = cx.new(|cx| EditorState::new(window, cx).language("yaml").line_number(true));
        let mut this = Self { controls, base: Mapping::new(), editor, yaml: false, error: None, saving: None, radial };
        let root = root_of(config);
        if !this.load(&root, window, cx) {
            this.show_yaml(&root, window, cx);
            this.error = Some(t!("dns.form_unsupported").into());
        }
        this
    }

    /// 填入表单。有表单表示不了的内容时不改动，返回 false。
    fn load(&mut self, root: &Mapping, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let contents: Option<Vec<Content>> =
            FIELDS.iter().map(|(_, key, kind)| read(*kind, yaml::get_path(root, &path(key)))).collect();
        let Some(contents) = contents else { return false };
        for (control, content) in self.controls.iter().zip(contents) {
            match (control, content) {
                (Control::Select(state), Content::Choice(choice)) => state.update(cx, |state, cx| match choice {
                    Some(choice) => state.set_selected_value(&choice, window, cx),
                    None => state.set_selected_index(None, window, cx),
                }),
                (Control::Input(state), Content::Text(text)) => {
                    state.update(cx, |state, cx| state.set_value(text, window, cx));
                }
                (Control::Editor(state), Content::Text(text)) => {
                    state.update(cx, |state, cx| state.set_value(text, window, cx));
                }
                _ => {}
            }
        }
        self.base = root.clone();
        true
    }

    fn show_yaml(&mut self, root: &Mapping, window: &mut Window, cx: &mut Context<Self>) {
        let text = serde_yaml_ng::to_string(root).unwrap_or_default();
        self.editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.yaml = true;
    }

    fn form_value(&self, cx: &App) -> Result<Mapping, SharedString> {
        let mut root = self.base.clone();
        for ((_, key, kind), control) in FIELDS.iter().zip(&self.controls) {
            let content = match control {
                Control::Select(state) => Content::Choice(state.read(cx).selected_value().copied()),
                Control::Input(state) => Content::Text(state.read(cx).value().to_string()),
                Control::Editor(state) => Content::Text(state.read(cx).value().to_string()),
            };
            let value = write(*kind, &content).map_err(|line| t!("dns.line_invalid", key = label(key), line = line))?;
            yaml::set_path(&mut root, &path(key), value);
        }
        // fallback-filter 的各项都留空时去掉整个键
        if let Some(Value::Mapping(dns)) = root.get_mut("dns")
            && dns.get("fallback-filter").and_then(Value::as_mapping).is_some_and(Mapping::is_empty)
        {
            dns.shift_remove("fallback-filter");
        }
        Ok(root)
    }

    fn yaml_value(&self, cx: &App) -> Result<Mapping, SharedString> {
        parse_root(&self.editor.read(cx).value())
    }

    fn value(&self, cx: &App) -> Result<Mapping, SharedString> {
        if self.yaml { self.yaml_value(cx) } else { self.form_value(cx) }
    }

    fn switch_view(&mut self, yaml: bool, window: &mut Window, cx: &mut Context<Self>) {
        if yaml == self.yaml {
            return;
        }
        let result = if yaml {
            self.form_value(cx).map(|root| self.show_yaml(&root, window, cx))
        } else {
            self.yaml_value(cx).and_then(|root| {
                if self.load(&root, window, cx) {
                    self.yaml = false;
                    Ok(())
                } else {
                    Err(t!("dns.form_unsupported").into())
                }
            })
        };
        self.error = result.err();
        cx.notify();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = root_of(&DnsConfig::default());
        if self.yaml {
            self.show_yaml(&root, window, cx);
        } else {
            self.load(&root, window, cx);
        }
        self.error = None;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        let root = match self.value(cx) {
            Ok(root) => root,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let take = |key: &str| root.get(key).and_then(Value::as_mapping).cloned().unwrap_or_default();
        let (dns, hosts) = (take("dns"), take("hosts"));
        let task = app::core(cx).update_dns(Timing::Immediate, move |config| {
            config.dns = dns;
            config.hosts = hosts;
        });
        self.error = None;
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = None;
                cx.notify();
                match result {
                    Ok(()) => this.radial.close(window, cx),
                    Err(e) => this.error = Some(e.detail.into()),
                }
            });
        }));
        cx.notify();
    }

    fn render_form(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        v_flex().gap_4().pr_3().children(GROUPS.into_iter().map(|group| {
            let fields = FIELDS.iter().zip(&self.controls).filter(|((g, ..), _)| *g == group).map(
                |((_, key, kind), control)| {
                    let height = if group == Group::Domains { LONG_LIST_HEIGHT } else { LIST_HEIGHT };
                    let field =
                        Field::new().label(SharedString::from(label(key))).child(render_control(control, height));
                    match *kind {
                        Kind::Map => field.description(SharedString::from(t!(format!("dns.desc.{}", label(key))))),
                        _ => field,
                    }
                },
            );
            let form = match group {
                Group::General => Form::horizontal().label_width(px(230.)).columns(2),
                Group::Domains => Form::vertical(),
                _ => Form::vertical().columns(2),
            };
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(SharedString::from(t!(format!("dns.group.{}", group.key())))),
                )
                .child(form.small().children(fields))
        }))
    }
}

fn render_control(control: &Control, height: f32) -> AnyElement {
    match control {
        Control::Select(state) => Select::new(state)
            .small()
            .cursor_pointer()
            .cleanable(true)
            .placeholder(SharedString::from(t!("dns.inherit")))
            .into_any_element(),
        Control::Input(state) => Input::new(state).small().into_any_element(),
        Control::Editor(state) => Editor::new(state).h(px(height)).into_any_element(),
    }
}

impl Render for DnsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport: f32 = window.viewport_size().height.into();
        let height = (viewport - CHROME).clamp(BODY_HEIGHT.0, BODY_HEIGHT.1);
        let saving = self.saving.is_some();
        let views = ButtonGroup::new("dns-view")
            .outline()
            .compact()
            .small()
            .child(
                Button::new("dns-form")
                    .cursor_pointer()
                    .label(SharedString::from(t!("dns.view_form")))
                    .selected(!self.yaml),
            )
            .child(Button::new("dns-yaml").cursor_pointer().label("YAML").selected(self.yaml))
            .on_click(cx.listener(|this, selected: &Vec<usize>, window, cx| {
                if let Some(&ix) = selected.first() {
                    this.switch_view(ix == 1, window, cx);
                }
            }));
        let body = if self.yaml {
            Editor::new(&self.editor).h(px(height)).into_any_element()
        } else {
            div()
                .id("dns-form-body")
                .h(px(height))
                .overflow_y_scrollbar()
                .child(self.render_form(cx))
                .into_any_element()
        };
        let footer = DialogFooter::new()
            .child(
                Button::new("dns-reset")
                    .ghost()
                    .label(SharedString::from(t!("common.reset_default")))
                    .disabled(saving)
                    .when(!saving, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("dns-cancel")
                    .cursor_pointer()
                    .label(SharedString::from(t!("common.cancel")))
                    .on_click(cx.listener(|this, _, window, cx| this.radial.close(window, cx))),
            )
            .child(
                Button::new("dns-save")
                    .primary()
                    .label(SharedString::from(t!("common.save")))
                    .loading(saving)
                    .disabled(saving)
                    .when(!saving, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(
                h_flex().gap_3().child(views).child(
                    div().text_sm().text_color(theme.muted_foreground).child(SharedString::from(t!("dns.hint"))),
                ),
            )
            .child(body)
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(footer)
    }
}

/// dns.yaml 中表单和 YAML 视图涉及的部分
fn root_of(config: &DnsConfig) -> Mapping {
    let mut root = Mapping::new();
    root.insert("dns".into(), Value::Mapping(config.dns.clone()));
    root.insert("hosts".into(), Value::Mapping(config.hosts.clone()));
    root
}

/// YAML 视图的内容：只能有 `dns` 和 `hosts` 两个映射
fn parse_root(text: &str) -> Result<Mapping, SharedString> {
    let map = yaml::parse_mapping(text).map_err(|e| SharedString::from(t!("dns.yaml_error", error = e)))?;
    let mut root = Mapping::new();
    for (key, value) in map {
        let name = key.as_str().unwrap_or_default();
        if !matches!(name, "dns" | "hosts") {
            let key = serde_yaml_ng::to_string(&key).unwrap_or_default();
            return Err(t!("dns.unknown_key", key = key.trim()).into());
        }
        let value = match value {
            Value::Null => Mapping::new(),
            Value::Mapping(map) => map,
            _ => return Err(t!("dns.not_mapping", key = name).into()),
        };
        root.insert(key, Value::Mapping(value));
    }
    Ok(root)
}

fn options(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Toggle => TOGGLE,
        Kind::Choice(options) => options,
        Kind::Text | Kind::List | Kind::Map => &[],
    }
}

fn path(key: &str) -> Vec<String> {
    key.split('.').map(str::to_owned).collect()
}

/// 标签就是 mihomo 的键名
fn label(key: &str) -> &str {
    key.rsplit('.').next().unwrap_or(key)
}

fn placeholder(key: &str) -> SharedString {
    match key {
        "dns.nameserver-policy" => "geosite:cn = https://dns.alidns.com/dns-query".into(),
        "hosts" => "router.lan = 192.168.1.1".into(),
        _ => t!("dns.inherit").into(),
    }
}

/// 值 → 表单内容；表单表示不了时返回 None
fn read(kind: Kind, value: Option<&Value>) -> Option<Content> {
    let value = value.filter(|v| !v.is_null());
    let Some(value) = value else {
        return Some(match kind {
            Kind::Toggle | Kind::Choice(_) => Content::Choice(None),
            Kind::Text | Kind::List | Kind::Map => Content::Text(String::new()),
        });
    };
    let one_line = |s: &str| !s.contains('\n');
    match (kind, value) {
        (Kind::Toggle, Value::Bool(b)) => Some(Content::Choice(Some(TOGGLE[usize::from(!*b)]))),
        (Kind::Choice(options), Value::String(s)) => {
            options.iter().find(|o| **o == s).map(|o| Content::Choice(Some(o)))
        }
        (Kind::Text, Value::String(s)) if one_line(s) => Some(Content::Text(s.clone())),
        (Kind::List, Value::Sequence(items)) => {
            let items: Option<Vec<&str>> =
                items.iter().map(|i| i.as_str().filter(|s| one_line(s) && !s.trim().is_empty())).collect();
            items.map(|items| Content::Text(items.join("\n")))
        }
        (Kind::Map, Value::Mapping(map)) => format_map(map).map(Content::Text),
        _ => None,
    }
}

/// 表单内容 → 值，`None` 表示不写这个键。格式不对时返回出错的行号。
fn write(kind: Kind, content: &Content) -> Result<Option<Value>, usize> {
    Ok(match (kind, content) {
        (Kind::Toggle, Content::Choice(choice)) => choice.map(|c| Value::Bool(c == TOGGLE[0])),
        (Kind::Choice(_), Content::Choice(choice)) => choice.map(Value::from),
        (Kind::Text, Content::Text(text)) => Some(text.trim()).filter(|t| !t.is_empty()).map(Value::from),
        (Kind::List, Content::Text(text)) => {
            let items: Vec<Value> = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(Value::from).collect();
            (!items.is_empty()).then_some(Value::Sequence(items))
        }
        (Kind::Map, Content::Text(text)) => Some(parse_map(text)?).filter(|m| !m.is_empty()).map(Value::Mapping),
        _ => None,
    })
}

/// 每行一条“键 = 值, 值”；只有一个值时写成字符串
fn parse_map(text: &str) -> Result<Mapping, usize> {
    let mut map = Mapping::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, values)) = line.split_once('=') else { return Err(n + 1) };
        let key = key.trim();
        let values: Vec<&str> = values.split(',').map(str::trim).filter(|v| !v.is_empty()).collect();
        let value = match values.as_slice() {
            _ if key.is_empty() => return Err(n + 1),
            [] => return Err(n + 1),
            [one] => Value::from(*one),
            many => Value::Sequence(many.iter().map(|v| Value::from(*v)).collect()),
        };
        map.insert(key.into(), value);
    }
    Ok(map)
}

/// `parse_map` 的反向；键或值中有 `=`、`,` 等写不回去的内容时返回 None
fn format_map(map: &Mapping) -> Option<String> {
    let usable = |s: &str, forbidden: &[char]| !s.trim().is_empty() && !s.contains(forbidden);
    let mut lines = Vec::with_capacity(map.len());
    for (key, value) in map {
        let key = key.as_str().filter(|k| usable(k, &['=', '\n']))?;
        let values: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Sequence(items) if !items.is_empty() => items.iter().map(Value::as_str).collect::<Option<_>>()?,
            _ => return None,
        };
        if !values.iter().all(|v| usable(v, &[',', '\n'])) {
            return None;
        }
        lines.push(format!("{key} = {}", values.join(", ")));
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(text: &str) -> Mapping {
        yaml::parse_mapping(text).unwrap()
    }

    #[test]
    fn map_lines() {
        let map =
            parse_map("geosite:cn,private = 223.5.5.5\n\n +.example.com=1.1.1.1, https://a/dns-query#x=1 \n").unwrap();
        assert_eq!(
            map,
            mapping("geosite:cn,private: 223.5.5.5\n'+.example.com': [1.1.1.1, 'https://a/dns-query#x=1']")
        );
        assert_eq!(
            format_map(&map).unwrap(),
            "geosite:cn,private = 223.5.5.5\n+.example.com = 1.1.1.1, https://a/dns-query#x=1"
        );
        assert_eq!(parse_map("a = 1\nno separator"), Err(2));
        assert_eq!(parse_map(" = 1"), Err(1));
        assert_eq!(parse_map("a = , "), Err(1));
        // 写不回去的内容
        assert_eq!(format_map(&mapping("a: 'x,y'")), None);
        assert_eq!(format_map(&mapping("a: { b: 1 }")), None);
        assert_eq!(format_map(&mapping("a: []")), None);
        assert_eq!(format_map(&mapping("1: x")), None);
    }

    #[test]
    fn read_and_write() {
        let text = |s: &str| Content::Text(s.to_owned());
        let choice = Kind::Choice(&["fake-ip", "redir-host"]);
        let cases: &[(Kind, &str, Option<Content>)] = &[
            (Kind::Toggle, "true", Some(Content::Choice(Some("true")))),
            (Kind::Toggle, "false", Some(Content::Choice(Some("false")))),
            (Kind::Toggle, "~", Some(Content::Choice(None))),
            (Kind::Toggle, "yes please", None),
            (choice, "redir-host", Some(Content::Choice(Some("redir-host")))),
            (choice, "other", None),
            (Kind::Text, "0.0.0.0:53", Some(text("0.0.0.0:53"))),
            (Kind::Text, "53", None),
            (Kind::List, "[a, b]", Some(text("a\nb"))),
            (Kind::List, "[a, 1]", None),
            (Kind::List, "a", None),
            (Kind::Map, "{a: b}", Some(text("a = b"))),
        ];
        for (kind, value, expected) in cases {
            let value: Value = serde_yaml_ng::from_str(value).unwrap();
            let content = read(*kind, Some(&value));
            assert_eq!(&content, expected, "{kind:?} {value:?}");
            // 能读进表单的值原样写回
            if let Some(content) = content {
                let written = write(*kind, &content).unwrap();
                assert_eq!(written.unwrap_or(Value::Null), value, "{kind:?}");
            }
        }
        assert_eq!(read(Kind::List, None), Some(text("")));
        assert_eq!(write(Kind::List, &text(" a \n\n b")), Ok(Some(serde_yaml_ng::from_str("[a, b]").unwrap())));
        assert_eq!(write(Kind::Text, &text("  ")), Ok(None));
        assert_eq!(write(Kind::Map, &text("")), Ok(None));
        assert_eq!(write(Kind::Map, &text("a = 1\nb")), Err(2));
    }

    #[test]
    fn root_keys() {
        let root = parse_root("dns: { enable: true }\nhosts: ~").unwrap();
        assert_eq!(root, mapping("dns: { enable: true }\nhosts: {}"));
        assert_eq!(parse_root("").unwrap(), Mapping::new());
        assert_eq!(parse_root("tun: {}").unwrap_err().as_ref(), t!("dns.unknown_key", key = "tun"));
        assert_eq!(parse_root("dns: [1]").unwrap_err().as_ref(), t!("dns.not_mapping", key = "dns"));
        assert!(parse_root("dns: [").unwrap_err().starts_with(&*t!("dns.yaml_error", error = "")));
    }

    #[test]
    fn default_config_fits_the_form() {
        let root = root_of(&DnsConfig::default());
        for (_, key, kind) in FIELDS {
            assert!(read(*kind, yaml::get_path(&root, &path(key))).is_some(), "{key}");
        }
    }

    #[test]
    fn texts() {
        for key in ["title", "hint", "view_form", "inherit", "form_unsupported", "desc.nameserver-policy", "desc.hosts"]
        {
            let key = format!("dns.{key}");
            assert_ne!(t!(&key), key);
        }
        for group in GROUPS {
            let key = format!("dns.group.{}", group.key());
            assert_ne!(t!(&key), key);
        }
    }
}
