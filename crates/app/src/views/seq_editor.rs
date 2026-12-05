//! 规则、节点和代理组增强项的可视化编辑（docs/05-profiles.md §7.2）。分“前置 / 原有 / 后置”三段：
//! 前置和后置可以增删改、拖动排序，原有条目可以标记删除。保存时按 CVR 的格式写回增强项文件
//! （prepend / append / delete），两边可以互相打开；文件中的其他键原样保留。

use std::collections::HashSet;
use std::rc::Rc;

use cm_config::enhance::seq::{SeqPatch, item_name, rule_key};
use cm_config::rule::Rule;
use cm_config::{ProfileKind, Uid};
use cm_core::profiles::SeqContext;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, VirtualListScrollHandle, WindowExt as _,
    h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Render, ScrollStrategy, SharedString, Size, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, Window, div, px, size,
};
use rust_i18n::t;
use serde_yaml_ng::Value;

use super::common::RadialDialog;
use super::group_form::{self, GroupForm};
use super::profile_editor;
use super::proxy_form::{self, ProxyForm};
use super::rule_form::{RuleForm, Submit};
use crate::app;
use crate::app::notify;

const DIALOG_WIDTH: f32 = 960.;
const ROW_HEIGHT: f32 = 34.;
const HEADER_HEIGHT: f32 = 30.;
/// 列表的高度随窗口变化，标题、提示、搜索框和按钮大约占这么高，另加表单的高度
const CHROME: f32 = 368.;
const RULE_FORM_HEIGHT: f32 = 32.;
const LIST_HEIGHT: (f32, f32) = (180., 560.);

/// 有可视化编辑的增强项
pub fn supports(kind: &ProfileKind) -> bool {
    Kind::of(kind).is_some()
}

/// 读出增强项文件、订阅中原有的条目和配置中的名字后打开。文件格式不对时只能编辑文本。
pub fn open(uid: Uid, window: &mut Window, cx: &mut App) {
    let task = app::core(cx).profiles().seq_context(uid.clone());
    window
        .spawn(cx, async move |cx| {
            let context = task.await;
            let _ = cx.update(|window, cx| match context {
                Ok(context) => match SeqPatch::parse(&context.text) {
                    Ok(patch) => show(uid, patch, context, window, cx),
                    Err(e) => {
                        notify::warning(t!("seq.invalid_file", error = e), cx);
                        profile_editor::edit_text(&uid, context.text, window, cx);
                    }
                },
                Err(e) => notify::core_error(&e, cx),
            });
        })
        .detach();
}

fn show(uid: Uid, patch: SeqPatch, context: SeqContext, window: &mut Window, cx: &mut App) {
    let profiles = app::models(cx).profiles.read(cx).get().clone();
    let Some(item) = profiles.find(&uid) else { return };
    let Some(kind) = Kind::of(&item.kind) else { return };
    let owner = profile_editor::owner(&profiles, &uid).map(|p| p.name.clone()).unwrap_or_default();
    let label = profile_editor::enhancement_label(&item.kind, &uid).unwrap_or_default();
    let title: SharedString = format!("{label} · {owner}").into();
    let hint: SharedString = t!(format!("seq.{}.hint", kind.key()), name = owner).into();
    let radial = RadialDialog::new();
    let view = cx.new(|cx| SeqEditor::new(uid, kind, hint, patch, context, radial.clone(), window, cx));
    window.open_dialog(cx, move |dialog, window, cx| {
        radial
            .apply(dialog, DIALOG_WIDTH, window, cx)
            .title(title.clone())
            .overlay_closable(false)
            // 回车留给表单
            .on_ok(|_, _, _| false)
            .child(view.clone())
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Rules,
    Proxies,
    Groups,
}

impl Kind {
    fn of(kind: &ProfileKind) -> Option<Self> {
        match kind {
            ProfileKind::Rules => Some(Kind::Rules),
            ProfileKind::Proxies => Some(Kind::Proxies),
            ProfileKind::Groups => Some(Kind::Groups),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Kind::Rules => "rules",
            Kind::Proxies => "proxies",
            Kind::Groups => "groups",
        }
    }

    /// 节点和代理组按名字比较：`delete` 中写名字，新增的同名条目替换原条目
    fn named(self) -> bool {
        self != Kind::Rules
    }

    /// 原有条目与 `delete` 中的条目比较用的键
    fn item_key(self, value: &Value) -> Option<String> {
        match self {
            Kind::Rules => rule_key(value),
            Kind::Proxies | Kind::Groups => item_name(value).map(str::to_owned),
        }
    }
}

/// 新增和修改条目的表单
enum Form {
    Rule(Entity<RuleForm>),
    Proxy(Entity<ProxyForm>),
    Group(Entity<GroupForm>),
}

impl Form {
    /// 表单中的条目；节点可以一次添加多个
    fn values(&self, cx: &App) -> Result<Vec<Value>, SharedString> {
        match self {
            Form::Rule(form) => form.read(cx).value(cx).map(|value| vec![value]),
            Form::Proxy(form) => form.read(cx).values(cx),
            Form::Group(form) => form.read(cx).value(cx).map(|value| vec![value]),
        }
    }

    fn load(&self, value: &Value, window: &mut Window, cx: &mut App) -> bool {
        match self {
            Form::Rule(form) => form.update(cx, |form, cx| form.load(value, window, cx)),
            Form::Proxy(form) => form.update(cx, |form, cx| form.load(value, window, cx)),
            Form::Group(form) => form.update(cx, |form, cx| form.load(value, window, cx)),
        }
    }

    fn reset(&self, window: &mut Window, cx: &mut App) {
        match self {
            Form::Rule(form) => form.update(cx, |form, cx| form.reset(window, cx)),
            Form::Proxy(form) => form.update(cx, |form, cx| form.reset(window, cx)),
            Form::Group(form) => form.update(cx, |form, cx| form.reset(window, cx)),
        }
    }

    fn height(&self, cx: &App) -> f32 {
        match self {
            Form::Rule(_) => RULE_FORM_HEIGHT,
            Form::Proxy(_) => proxy_form::HEIGHT,
            Form::Group(form) => form.read(cx).height(cx),
        }
    }

    fn element(&self) -> AnyElement {
        match self {
            Form::Rule(form) => form.clone().into_any_element(),
            Form::Proxy(form) => form.clone().into_any_element(),
            Form::Group(form) => form.clone().into_any_element(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Prepend,
    Original,
    Append,
}

const SECTIONS: [Section; 3] = [Section::Prepend, Section::Original, Section::Append];

impl Section {
    fn key(self) -> &'static str {
        match self {
            Section::Prepend => "prepend",
            Section::Original => "original",
            Section::Append => "append",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Row {
    Header(Section),
    Item(Section, usize),
    /// 段里没有条目，或者都被搜索过滤掉了
    Empty(Section),
}

/// 拖动中的条目，只有前置和后置可以拖
#[derive(Clone)]
struct Dragged {
    section: Section,
    ix: usize,
    text: SharedString,
}

/// 拖动时跟着鼠标的预览，代理组表单的成员也用它
pub(super) struct DragPreview(pub(super) SharedString);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1()
            .max_w(px(480.))
            .truncate()
            .text_sm()
            .bg(theme.background)
            .border_1()
            .border_color(theme.drag_border)
            .rounded(theme.radius)
            .shadow_md()
            .child(self.0.clone())
    }
}

/// 一行显示的内容
struct Line {
    tag: SharedString,
    text: SharedString,
    /// 规则的目标，节点的地址，代理组的成员
    detail: Option<SharedString>,
}

impl Line {
    /// 认不出的条目整行显示
    fn of(kind: Kind, value: &Value) -> Self {
        let line = match kind {
            Kind::Rules => Self::rule(value),
            Kind::Proxies => Self::proxy(value),
            Kind::Groups => Self::group(value),
        };
        line.unwrap_or_else(|| Self { tag: "?".into(), text: one_line(value).into(), detail: None })
    }

    fn rule(value: &Value) -> Option<Self> {
        let rule = value.as_str().and_then(Rule::parse)?;
        let mut text = rule.payload;
        for param in &rule.params {
            text.push_str(&format!(" · {param}"));
        }
        Some(Self { tag: rule.kind.into(), text: text.into(), detail: Some(format!("→ {}", rule.target).into()) })
    }

    fn proxy(value: &Value) -> Option<Self> {
        let name = value.get("name")?.as_str()?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("?");
        let detail = value.get("server").map(|server| {
            let server = one_line(server);
            let server = if server.contains(':') { format!("[{server}]") } else { server };
            match value.get("port") {
                Some(port) => format!("{server}:{}", one_line(port)),
                None => server,
            }
        });
        Some(Self { tag: kind.to_owned().into(), text: name.to_owned().into(), detail: detail.map(Into::into) })
    }

    /// 成员、`use` 的 provider 和 include-all 系列开关
    fn group(value: &Value) -> Option<Self> {
        let name = value.get("name")?.as_str()?;
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("?");
        let list = |key| match value.get(key) {
            Some(Value::Sequence(items)) if !items.is_empty() => {
                Some(items.iter().map(one_line).collect::<Vec<_>>().join(", "))
            }
            _ => None,
        };
        let mut parts: Vec<String> = list("proxies").into_iter().collect();
        parts.extend(list("use").map(|providers| format!("use: {providers}")));
        let include_all = group_form::INCLUDE_ALL.iter().filter(|key| value.get(**key) == Some(&Value::Bool(true)));
        parts.extend(include_all.map(|key| key.to_string()));
        let detail = (!parts.is_empty()).then(|| parts.join(" · ").into());
        Some(Self { tag: kind.to_owned().into(), text: name.to_owned().into(), detail })
    }

    fn matches(&self, query: &str) -> bool {
        let contains = |s: &str| s.to_lowercase().contains(query);
        contains(&self.tag) || contains(&self.text) || self.detail.as_deref().is_some_and(contains)
    }
}

fn one_line(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => serde_yaml_ng::to_string(other).unwrap_or_default().trim().replace('\n', " "),
    }
}

struct SeqEditor {
    uid: Uid,
    kind: Kind,
    hint: SharedString,
    /// 打开时的文件内容；没有修改时“编辑文本”用它，保留注释
    text: String,
    patch: SeqPatch,
    original: Vec<Line>,
    /// 原有条目与 `delete` 中的条目比较用的键
    original_keys: Vec<Option<String>>,
    deleted: HashSet<String>,
    /// 前置和后置中节点的名字，同名的原有节点会被替换
    added_names: HashSet<String>,
    form: Form,
    search: Entity<InputState>,
    rows: Rc<Vec<Row>>,
    sizes: Rc<Vec<Size<Pixels>>>,
    scroll: VirtualListScrollHandle,
    /// 表单正在修改的条目
    editing: Option<(Section, usize)>,
    form_error: Option<SharedString>,
    error: Option<SharedString>,
    saving: Option<Task<()>>,
    dirty: bool,
    radial: RadialDialog,
    _subscriptions: Vec<Subscription>,
}

impl SeqEditor {
    fn new(
        uid: Uid,
        kind: Kind,
        hint: SharedString,
        patch: SeqPatch,
        context: SeqContext,
        radial: RadialDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!(format!("seq.{}.search", kind.key()))));
        let mut subscriptions = vec![cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.rebuild(cx);
            }
        })];
        let form = match kind {
            Kind::Rules => {
                let form = cx.new(|cx| RuleForm::new(Rc::new(context.names), window, cx));
                subscriptions.push(cx.subscribe_in(&form, window, Self::form_submitted));
                Form::Rule(form)
            }
            Kind::Proxies => Form::Proxy(cx.new(|cx| ProxyForm::new(window, cx))),
            Kind::Groups => {
                let form = cx.new(|cx| GroupForm::new(Rc::new(context.names), window, cx));
                subscriptions.push(cx.subscribe_in(&form, window, Self::form_submitted));
                Form::Group(form)
            }
        };
        let mut this = Self {
            uid,
            kind,
            hint,
            text: context.text,
            original: context.original.iter().map(|v| Line::of(kind, v)).collect(),
            original_keys: context.original.iter().map(|v| kind.item_key(v)).collect(),
            deleted: HashSet::new(),
            added_names: HashSet::new(),
            patch,
            form,
            search,
            rows: Rc::default(),
            sizes: Rc::default(),
            scroll: VirtualListScrollHandle::new(),
            editing: None,
            form_error: None,
            error: None,
            saving: None,
            dirty: false,
            radial,
            _subscriptions: subscriptions,
        };
        this.sync_deleted();
        this.sync_form(window, cx);
        this.rebuild(cx);
        this
    }

    /// 表单中按回车：修改时等于“更新”，否则添加到前置
    fn form_submitted<F>(&mut self, _: &Entity<F>, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let section = self.editing.map_or(Section::Prepend, |(s, _)| s);
        self.submit(section, window, cx);
    }

    /// 代理组的成员还可以是前置和后置中的组
    fn sync_form(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Form::Group(form) = &self.form {
            let added = self.patch.prepend.iter().chain(&self.patch.append);
            let added = added.filter_map(item_name).map(str::to_owned).collect();
            form.update(cx, |form, cx| form.set_added(added, window, cx));
        }
    }

    fn list(&self, section: Section) -> &[Value] {
        match section {
            Section::Prepend => &self.patch.prepend,
            Section::Append => &self.patch.append,
            Section::Original => &[],
        }
    }

    fn list_mut(&mut self, section: Section) -> Option<&mut Vec<Value>> {
        match section {
            Section::Prepend => Some(&mut self.patch.prepend),
            Section::Append => Some(&mut self.patch.append),
            Section::Original => None,
        }
    }

    fn len(&self, section: Section) -> usize {
        match section {
            Section::Original => self.original.len(),
            _ => self.list(section).len(),
        }
    }

    fn sync_deleted(&mut self) {
        self.deleted = self.patch.delete.iter().filter_map(|v| self.kind.item_key(v)).collect();
    }

    fn is_deleted(&self, ix: usize) -> bool {
        self.original_keys[ix].as_ref().is_some_and(|k| self.deleted.contains(k))
    }

    fn is_replaced(&self, ix: usize) -> bool {
        self.kind.named() && self.original_keys[ix].as_ref().is_some_and(|k| self.added_names.contains(k))
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        if self.kind.named() {
            let added = self.patch.prepend.iter().chain(&self.patch.append);
            self.added_names = added.filter_map(item_name).map(str::to_owned).collect();
        }
        let query = self.search.read(cx).value().trim().to_lowercase();
        let mut rows = Vec::new();
        for section in SECTIONS {
            rows.push(Row::Header(section));
            let start = rows.len();
            for ix in 0..self.len(section) {
                let matched = query.is_empty()
                    || match section {
                        Section::Original => self.original[ix].matches(&query),
                        _ => Line::of(self.kind, &self.list(section)[ix]).matches(&query),
                    };
                if matched {
                    rows.push(Row::Item(section, ix));
                }
            }
            if rows.len() == start {
                rows.push(Row::Empty(section));
            }
        }
        let height = |row: &Row| if matches!(row, Row::Header(_)) { HEADER_HEIGHT } else { ROW_HEIGHT };
        self.sizes = Rc::new(rows.iter().map(|row| size(px(0.), px(height(row)))).collect());
        self.rows = Rc::new(rows);
        cx.notify();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.error = None;
        self.rebuild(cx);
    }

    fn scroll_to(&self, section: Section, ix: usize) {
        let row = self.rows.iter().position(|r| matches!(r, Row::Item(s, i) if *s == section && *i == ix));
        if let Some(row) = row {
            self.scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
    }

    /// 新增到前置的开头或后置的末尾，一次添加多个时保持顺序；正在修改时替换原条目
    fn submit(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let values = self.form.values(cx).and_then(|values| self.check(&values).map(|_| values));
        let values = match values {
            Ok(values) => values,
            Err(e) => {
                self.form_error = Some(e);
                cx.notify();
                return;
            }
        };
        let (section, range) = match self.editing.take() {
            Some((section, ix)) => (section, ix..ix + 1),
            None => {
                let at = if section == Section::Prepend { 0 } else { self.len(section) };
                (section, at..at)
            }
        };
        let ix = range.start;
        self.list_mut(section).expect("adding to prepend or append").splice(range, values);
        self.form_error = None;
        self.form.reset(window, cx);
        self.sync_form(window, cx);
        self.changed(cx);
        self.scroll_to(section, ix);
    }

    /// 修改时只能写一项；节点的名字不能与其他新增的条目重复
    fn check(&self, values: &[Value]) -> Result<(), SharedString> {
        if self.editing.is_some() && values.len() != 1 {
            return Err(t!("seq.one_only").into());
        }
        if !self.kind.named() {
            return Ok(());
        }
        let mut names = HashSet::new();
        for section in [Section::Prepend, Section::Append] {
            for (ix, value) in self.list(section).iter().enumerate() {
                if self.editing != Some((section, ix))
                    && let Some(name) = item_name(value)
                {
                    names.insert(name);
                }
            }
        }
        for name in values.iter().filter_map(item_name) {
            if !names.insert(name) {
                return Err(t!("seq.duplicate_name", name = name).into());
            }
        }
        Ok(())
    }

    fn edit(&mut self, section: Section, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.list(section)[ix].clone();
        if self.form.load(&value, window, cx) {
            self.editing = Some((section, ix));
            self.form_error = None;
        } else {
            self.form_error = Some(t!(format!("seq.{}.cannot_edit", self.kind.key())).into());
        }
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.form_error = None;
        self.form.reset(window, cx);
        cx.notify();
    }

    fn remove(&mut self, section: Section, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(list) = self.list_mut(section) else { return };
        list.remove(ix);
        // 下标变了，不再修改原来的条目
        self.editing = None;
        self.sync_form(window, cx);
        self.changed(cx);
    }

    /// 标记删除或恢复原有条目。删除时写名字（规则写整条），恢复时去掉 `delete` 中所有相同的条目。
    fn toggle_delete(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(key) = self.original_keys[ix].clone() else { return };
        if self.deleted.contains(&key) {
            let kind = self.kind;
            self.patch.delete.retain(|v| kind.item_key(v).as_ref() != Some(&key));
        } else {
            self.patch.delete.push(Value::from(key));
        }
        self.sync_deleted();
        self.changed(cx);
    }

    /// 放到 `section` 的第 `at` 个位置
    fn drop_at(&mut self, dragged: &Dragged, section: Section, at: usize, cx: &mut Context<Self>) {
        if section == Section::Original || (dragged.section == section && dragged.ix == at) {
            return;
        }
        let Some(value) = self.list_mut(dragged.section).map(|l| l.remove(dragged.ix)) else { return };
        let list = self.list_mut(section).expect("dropping on prepend or append");
        list.insert(at.min(list.len()), value);
        self.editing = None;
        self.changed(cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        if !self.dirty {
            self.radial.close(window, cx);
            return;
        }
        let uid = self.uid.clone();
        let task = app::core(cx).profiles().save_content(uid.clone(), self.patch.to_yaml());
        self.error = None;
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = None;
                match result {
                    Ok(_) => {
                        profile_editor::report_saved(&uid, cx);
                        this.radial.close(window, cx);
                    }
                    Err(e) => this.error = Some(e.detail.into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 换成文本编辑，带着尚未保存的修改
    fn edit_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = if self.dirty { self.patch.to_yaml() } else { self.text.clone() };
        self.radial.close(window, cx);
        profile_editor::edit_text(&self.uid, text, window, cx);
    }

    fn render_list(&self, height: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .relative()
            .h(px(height))
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_hidden()
            .child(
                v_virtual_list(cx.entity(), "seq-rows", self.sizes.clone(), |this, range, _, cx| {
                    let rows = this.rows.clone();
                    range.map(|ix| this.render_row(ix, rows[ix], cx)).collect::<Vec<_>>()
                })
                .track_scroll(&self.scroll),
            )
            .child(Scrollbar::vertical(&self.scroll))
    }

    fn render_row(&self, row_ix: usize, row: Row, cx: &mut Context<Self>) -> AnyElement {
        match row {
            Row::Header(section) => self.render_header(section, cx).into_any_element(),
            Row::Empty(section) => self.render_empty(row_ix, section, cx).into_any_element(),
            Row::Item(Section::Original, ix) => self.render_original(row_ix, ix, cx).into_any_element(),
            Row::Item(section, ix) => self.render_added(row_ix, section, ix, cx).into_any_element(),
        }
    }

    fn render_header(&self, section: Section, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let n = self.len(section);
        let title = match section {
            Section::Original => {
                let deleted = (0..n).filter(|ix| self.is_deleted(*ix)).count();
                let replaced = (0..n).filter(|ix| self.is_replaced(*ix)).count();
                let mut title = t!("seq.section_original", n = n, deleted = deleted).into_owned();
                if replaced > 0 {
                    title.push_str(&t!("seq.section_replaced", n = replaced));
                }
                title.into()
            }
            _ => t!(format!("seq.section_{}", section.key()), n = n),
        };
        let header = h_flex()
            .id(SharedString::from(format!("seq-header-{}", section.key())))
            .h(px(HEADER_HEIGHT))
            .px_3()
            .items_center()
            .bg(theme.muted)
            .text_xs()
            .font_semibold()
            .text_color(theme.muted_foreground)
            .child(SharedString::from(title));
        drop_target(header, section, 0, cx)
    }

    fn render_empty(&self, row_ix: usize, section: Section, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = !self.search.read(cx).value().trim().is_empty();
        let key = match section {
            _ if searching => "no_match",
            Section::Original => "empty_original",
            _ => "empty_added",
        };
        let row = h_flex()
            .id(("seq-empty", row_ix))
            .h(px(ROW_HEIGHT))
            .px_3()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(SharedString::from(t!(format!("seq.{}.{key}", self.kind.key()))));
        drop_target(row, section, 0, cx)
    }

    fn render_original(&self, row_ix: usize, ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let deleted = self.is_deleted(ix);
        let replaced = self.is_replaced(ix);
        let muted = cx.theme().muted_foreground;
        let (icon, tooltip) = if deleted { (Lucide::Undo2, "seq.restore") } else { (Lucide::Trash, "seq.delete") };
        let action = Button::new(("seq-toggle", row_ix))
            .xsmall()
            .ghost()
            .icon(Icon::from(icon))
            .tooltip(SharedString::from(t!(tooltip)))
            .disabled(self.original_keys[ix].is_none())
            .when(self.original_keys[ix].is_some(), |this| this.cursor_pointer())
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_delete(ix, cx)));
        line_row(row_ix, ix, &self.original[ix], deleted, false, cx)
            .when(replaced, |this| {
                this.text_color(muted).child(Tag::warning().xsmall().child(SharedString::from(t!("seq.replaced"))))
            })
            .child(action)
    }

    fn render_added(&self, row_ix: usize, section: Section, ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let line = Line::of(self.kind, &self.list(section)[ix]);
        let editing = self.editing == Some((section, ix));
        let dragged = Dragged { section, ix, text: format!("{} {}", line.tag, line.text).into() };
        let row = line_row(row_ix, ix, &line, false, true, cx)
            .when(editing, |this| this.bg(theme.accent))
            .child(
                Button::new(("seq-edit", row_ix))
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::Pencil))
                    .tooltip(SharedString::from(t!("common.edit")))
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(section, ix, window, cx))),
            )
            .child(
                Button::new(("seq-remove", row_ix))
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::X))
                    .tooltip(SharedString::from(t!("seq.remove")))
                    .on_click(cx.listener(move |this, _, window, cx| this.remove(section, ix, window, cx))),
            )
            .cursor_grab()
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| DragPreview(dragged.text.clone())));
        drop_target(row, section, ix, cx)
    }

    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.form, Form::Group(_)) {
            let theme = cx.theme();
            let buttons = match self.editing {
                Some((section, _)) => h_flex()
                    .gap_2()
                    .flex_none()
                    .child(
                        Button::new("seq-cancel-edit")
                            .small()
                            .cursor_pointer()
                            .label(SharedString::from(t!("common.cancel")))
                            .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
                    )
                    .child(
                        Button::new("seq-update")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Check))
                            .label(SharedString::from(t!("seq.update")))
                            .on_click(cx.listener(move |this, _, window, cx| this.submit(section, window, cx))),
                    ),
                None => h_flex()
                    .gap_2()
                    .flex_none()
                    .child(
                        Button::new("seq-add-prepend")
                            .small()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::ArrowUpToLine))
                            .label(SharedString::from(t!("seq.add_prepend")))
                            .on_click(cx.listener(|this, _, window, cx| this.submit(Section::Prepend, window, cx))),
                    )
                    .child(
                        Button::new("seq-add-append")
                            .small()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::ArrowDownToLine))
                            .label(SharedString::from(t!("seq.add_append")))
                            .on_click(cx.listener(|this, _, window, cx| this.submit(Section::Append, window, cx))),
                    ),
            };
            return v_flex()
                .gap_3()
                .p_3()
                .bg(theme.muted.opacity(0.35))
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius)
                .child(self.form.element())
                .child(
                    h_flex()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .items_center()
                        .child(div().flex_1().min_w_0().when_some(self.form_error.clone(), |this, error| {
                            this.text_sm().text_color(theme.danger).child(error)
                        }))
                        .child(buttons),
                )
                .into_any_element();
        }
        // 节点表单是多行编辑器，按钮竖着排在右边
        let multiline = matches!(self.form, Form::Proxy(_));
        let buttons = if multiline { v_flex().items_stretch() } else { h_flex() };
        let buttons = match self.editing {
            Some((section, _)) => buttons
                .gap_2()
                .child(
                    Button::new("seq-update")
                        .small()
                        .primary()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Check))
                        .label(SharedString::from(t!("seq.update")))
                        .on_click(cx.listener(move |this, _, window, cx| this.submit(section, window, cx))),
                )
                .child(
                    Button::new("seq-cancel-edit")
                        .small()
                        .cursor_pointer()
                        .label(SharedString::from(t!("common.cancel")))
                        .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
                ),
            None => buttons
                .gap_2()
                .child(
                    Button::new("seq-add-prepend")
                        .small()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::ArrowUpToLine))
                        .label(SharedString::from(t!("seq.add_prepend")))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(Section::Prepend, window, cx))),
                )
                .child(
                    Button::new("seq-add-append")
                        .small()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::ArrowDownToLine))
                        .label(SharedString::from(t!("seq.add_append")))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(Section::Append, window, cx))),
                ),
        };
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .when(multiline, |this| this.items_start())
                    .child(div().flex_1().min_w_0().child(self.form.element()))
                    .child(buttons),
            )
            .when_some(self.form_error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .into_any_element()
    }
}

impl Render for SeqEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport: f32 = window.viewport_size().height.into();
        let height = (viewport - CHROME - self.form.height(cx)).clamp(LIST_HEIGHT.0, LIST_HEIGHT.1);
        let saving = self.saving.is_some();
        let footer = DialogFooter::new()
            .child(
                Button::new("seq-edit-text")
                    .ghost()
                    .icon(Icon::from(Lucide::Code))
                    .label(SharedString::from(t!("seq.edit_text")))
                    .disabled(saving)
                    .when(!saving, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, window, cx| this.edit_text(window, cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("seq-cancel")
                    .cursor_pointer()
                    .label(SharedString::from(t!("common.cancel")))
                    .on_click(cx.listener(|this, _, window, cx| this.radial.close(window, cx))),
            )
            .child(
                Button::new("seq-save")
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
            .child(div().text_sm().text_color(theme.muted_foreground).child(self.hint.clone()))
            .child(self.render_form(cx))
            .child(
                Input::new(&self.search).small().prefix(Icon::from(Lucide::Search).small()).cleanable(true).w(px(280.)),
            )
            .child(self.render_list(height, cx))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(footer)
    }
}

/// 一行：序号、类型、内容、目标或地址，后面由调用方加按钮。可以拖动的行在序号前显示手柄。
fn line_row(
    row_ix: usize,
    ix: usize,
    line: &Line,
    deleted: bool,
    draggable: bool,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    h_flex()
        .id(("seq-row", row_ix))
        .h(px(ROW_HEIGHT))
        .px_3()
        .gap_2()
        .border_b_1()
        .border_color(theme.border)
        .text_sm()
        .when(deleted, |this| this.line_through().text_color(muted))
        .child(
            h_flex()
                .w(px(56.))
                .flex_none()
                .gap_1()
                .text_xs()
                .text_color(muted)
                .when(draggable, |this| this.child(Icon::from(Lucide::GripVertical).xsmall()))
                .child(format!("{}", ix + 1)),
        )
        .child(Tag::secondary().xsmall().child(line.tag.clone()))
        .child(div().flex_1().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(line.text.clone()))
        .when_some(line.detail.clone(), |this, detail| {
            this.child(div().max_w(px(260.)).flex_none().truncate().text_color(muted).child(detail))
        })
}

/// 前置和后置的行可以接收拖来的条目，放到第 `at` 个位置
fn drop_target(
    row: gpui_kit::Stateful<gpui_kit::Div>,
    section: Section,
    at: usize,
    cx: &mut Context<SeqEditor>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    if section == Section::Original {
        return row;
    }
    row.drag_over::<Dragged>(|style, _, _, cx| style.bg(cx.theme().drop_target))
        .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.drop_at(dragged, section, at, cx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_for_each_kind() {
        for kind in [Kind::Rules, Kind::Proxies, Kind::Groups] {
            for key in ["hint", "search", "empty_added", "empty_original", "no_match", "cannot_edit"] {
                let key = format!("seq.{}.{key}", kind.key());
                assert!(!t!(&key).ends_with(&key), "{key}");
            }
        }
        for key in ["groups", "proxies", "builtin", "sub_rules", "other"] {
            let key = format!("seq.target_group.{key}");
            assert!(!t!(&key).ends_with(&key), "{key}");
        }
        for key in [
            "name",
            "optional",
            "regex",
            "hidden",
            "members",
            "members_label",
            "providers",
            "advanced",
            "advanced_hint",
            "advanced_hint_auto",
            "configured",
            "search",
            "no_members",
            "added_groups",
            "name_required",
            "name_builtin",
            "self_member",
            "members_required",
            "url_invalid",
            "interval_invalid",
            "tolerance_invalid",
        ] {
            let key = format!("seq.group.{key}");
            assert!(!t!(&key).ends_with(&key), "{key}");
        }
        assert!(t!("seq.nothing").ends_with("seq.nothing"));
    }

    #[test]
    fn group_lines() {
        let line = |text: &str| Line::of(Kind::Groups, &serde_yaml_ng::from_str(text).unwrap());
        let group = line("{name: Auto, type: url-test, proxies: [A, B], use: [p], include-all-proxies: true}");
        assert_eq!((group.tag.as_ref(), group.text.as_ref()), ("url-test", "Auto"));
        assert_eq!(group.detail.as_deref(), Some("A, B · use: p · include-all-proxies"));
        assert_eq!(line("{name: Empty, type: select}").detail, None);
        assert_eq!(line("just text").tag.as_ref(), "?");
    }
}
