//! 规则页：当前配置的规则（可以临时停用）和规则集（立即更新）（docs/06-ui.md §4）。
//! 数据和界面状态在 [`RulesModel`] 里，切换页面后保留。

use std::time::SystemTime;

use cg_mihomo::{Rule, RuleProvider};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyTitle};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Stateful, Styled as _, Subscription, Window, div, px,
};
use rust_i18n::t;

use super::common::{centered, empty, icon_media, not_running, spinner};
use crate::app::rules::{self, RulesModel, Tab};
use crate::app::{self, notify};
use crate::fmt;

const TABS: [Tab; 2] = [Tab::Rules, Tab::Providers];

impl Tab {
    fn key(self) -> &'static str {
        match self {
            Tab::Rules => "rules",
            Tab::Providers => "providers",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Index,
    Kind,
    Payload,
    Proxy,
    Hits,
    LastHit,
    Enabled,
}

const COLS: &[Col] = &[Col::Index, Col::Kind, Col::Payload, Col::Proxy, Col::Hits, Col::LastHit, Col::Enabled];

impl Col {
    fn key(self) -> &'static str {
        match self {
            Col::Index => "index",
            Col::Kind => "kind",
            Col::Payload => "payload",
            Col::Proxy => "proxy",
            Col::Hits => "hits",
            Col::LastHit => "last_hit",
            Col::Enabled => "enabled",
        }
    }

    fn width(self) -> f32 {
        match self {
            Col::Index => 60.,
            Col::Kind => 140.,
            Col::Payload => 320.,
            Col::Proxy => 180.,
            Col::Hits => 80.,
            Col::LastHit => 110.,
            Col::Enabled => 64.,
        }
    }

    fn title(self) -> SharedString {
        t!(format!("rules.col.{}", self.key())).into()
    }

    fn text(self, rule: &Rule, now: SystemTime) -> String {
        let extra = rule.extra.as_ref();
        match self {
            // 内核从 0 开始编号
            Col::Index => (rule.index + 1).to_string(),
            Col::Kind => rule.kind.clone(),
            Col::Payload => rule.payload.clone(),
            Col::Proxy => rule.proxy.clone(),
            Col::Hits => extra.map(|e| e.hit_count.to_string()).unwrap_or_default(),
            Col::LastHit => {
                extra.and_then(|e| SystemTime::try_from(e.hit_at?).ok()).map(|at| fmt::ago(at, now)).unwrap_or_default()
            }
            Col::Enabled => String::new(),
        }
    }
}

struct RulesTable {
    model: Entity<RulesModel>,
}

impl TableDelegate for RulesTable {
    fn columns_count(&self, _: &App) -> usize {
        COLS.len()
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.model.read(cx).rows().len()
    }

    fn column(&self, col_ix: usize, cx: &App) -> Column {
        let col = COLS[col_ix];
        let width = self.model.read(cx).columns().width(col.key()).unwrap_or(px(col.width()));
        let column = Column::new(col.key(), col.title()).width(width).movable(false);
        match col {
            Col::Enabled => column.resizable(false).text_center(),
            Col::Index | Col::Hits | Col::LastHit => column.text_right(),
            _ => column,
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let disabled = self.model.read(cx).row(row_ix).and_then(|r| r.extra.as_ref()).is_some_and(|e| e.disabled);
        div().id(("row", row_ix)).when(disabled, |this| this.text_color(cx.theme().muted_foreground))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let model = self.model.read(cx);
        // 填满表格的空行也走这里
        let Some(rule) = model.row(row_ix) else {
            return div().into_any_element();
        };
        match COLS[col_ix] {
            Col::Enabled => {
                // 旧版内核没有启用状态
                let Some(extra) = &rule.extra else {
                    return div().into_any_element();
                };
                let ix = model.rows()[row_ix];
                let model = self.model.clone();
                Switch::new(("enabled", row_ix))
                    .small()
                    .cursor_pointer()
                    .checked(!extra.disabled)
                    .tooltip(SharedString::from(t!("rules.toggle")))
                    .on_click(move |&checked, _, cx| model.update(cx, |model, cx| model.set_disabled(ix, !checked, cx)))
                    .into_any_element()
            }
            col => div().w_full().truncate().child(col.text(rule, SystemTime::now())).into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        let rule = self.model.read(cx).row(row_ix)?;
        let col = *COLS.get(col_ix)?;
        (col != Col::Enabled).then(|| col.text(rule, SystemTime::now()).into())
    }
}

pub struct RulesPage {
    model: Entity<RulesModel>,
    table: Entity<TableState<RulesTable>>,
    search: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl RulesPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let model = models.rules.clone();
        model.update(cx, |model, cx| model.acquire(cx));
        cx.on_release(|this, cx| this.model.update(cx, |model, _| model.release())).detach();

        let query = model.read(cx).query().to_owned();
        let delegate = RulesTable { model: model.clone() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_movable(false).row_selectable(false));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("rules.search")).default_value(query));
        let subscriptions = vec![
            cx.observe(&model, |this, _, cx| {
                this.table.update(cx, |_, cx| cx.notify());
                cx.notify();
            }),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.subscribe(&table, |this, _, event: &TableEvent, cx| {
                if let TableEvent::ColumnWidthsChanged(widths) = event {
                    let widths = COLS.iter().zip(widths).map(|(col, width)| (col.key(), *width, px(col.width())));
                    this.model.update(cx, |model, cx| model.update_columns(|columns| columns.set_widths(widths), cx));
                }
            }),
            cx.subscribe(&search, |this, search, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let query = search.read(cx).value().to_string();
                    this.model.update(cx, |model, cx| model.set_query(query, cx));
                }
            }),
        ];
        Self { model, table, search, _subscriptions: subscriptions }
    }

    fn render_header(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let tab = model.tab();
        let counts = [model.rules().len(), model.providers().len()];
        let buttons = TABS.iter().zip(counts).map(|(&t, n)| {
            let label = match t {
                Tab::Rules => t!("rules.rules", n = n),
                Tab::Providers => t!("rules.providers", n = n),
            };
            Button::new(t.key()).cursor_pointer().label(SharedString::from(label)).selected(tab == t)
        });
        let updatable = model.providers().iter().any(rules::updatable);
        let updating = model.updating_all();
        let fetching = model.fetching();
        let (tabs, update_all, refresh) = (self.model.clone(), self.model.clone(), self.model.clone());
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(ButtonGroup::new("tab").outline().compact().small().children(buttons).on_click(
                move |selected: &Vec<usize>, _, cx| {
                    if let Some(&ix) = selected.first() {
                        tabs.update(cx, |model, cx| model.set_tab(TABS[ix], cx));
                    }
                },
            ))
            .child(
                div()
                    .w(px(240.))
                    .child(Input::new(&self.search).small().prefix(Icon::from(Lucide::Search).small()).cleanable(true)),
            )
            .child(div().flex_1())
            .when(tab == Tab::Providers && updatable, |this| {
                this.child(
                    Button::new("update-all")
                        .small()
                        .ghost()
                        .icon(Icon::from(Lucide::RefreshCw))
                        .loading_icon(Icon::from(Lucide::RefreshCw))
                        .label(SharedString::from(t!("providers.update_all")))
                        .loading(updating)
                        .disabled(!running || updating)
                        .when(running && !updating, |this| this.cursor_pointer())
                        .on_click(move |_, _, cx| update_all.update(cx, |model, cx| model.update_all(cx))),
                )
            })
            .child(
                Button::new("refresh")
                    .small()
                    .ghost()
                    .icon(Icon::from(Lucide::RotateCw))
                    .loading_icon(Icon::from(Lucide::RotateCw))
                    .tooltip(SharedString::from(t!("common.refresh")))
                    .loading(fetching)
                    .disabled(!running || fetching)
                    .when(running && !fetching, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| refresh.update(cx, |model, cx| model.refresh(cx))),
            )
    }

    fn render_loading(&self, cx: &App) -> AnyElement {
        let model = self.model.read(cx);
        if model.fetching() {
            return centered(spinner()).into_any_element();
        }
        let Some(err) = model.error() else {
            return centered(spinner()).into_any_element();
        };
        let refresh = self.model.clone();
        centered(
            Empty::new()
                .header(
                    EmptyHeader::new()
                        .media(icon_media(Lucide::ListTree))
                        .title(EmptyTitle::new().child(SharedString::from(notify::error_title(err))))
                        .description(EmptyDescription::new().child(err.detail.clone())),
                )
                .content(
                    EmptyContent::new().child(
                        Button::new("retry-rules")
                            .primary()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::RotateCw))
                            .label(SharedString::from(t!("common.refresh")))
                            .on_click(move |_, _, cx| refresh.update(cx, |model, cx| model.refresh(cx))),
                    ),
                ),
        )
        .into_any_element()
    }

    fn render_rules(&self, cx: &App) -> AnyElement {
        let model = self.model.read(cx);
        if !model.rows().is_empty() {
            DataTable::new(&self.table).small().into_any_element()
        } else if !model.loaded() {
            self.render_loading(cx)
        } else if !model.query().trim().is_empty() {
            empty(Lucide::Search, t!("rules.no_match"), None).into_any_element()
        } else {
            empty(Lucide::ListTree, t!("rules.empty"), None).into_any_element()
        }
    }

    fn render_providers(&self, cx: &App) -> AnyElement {
        let model = self.model.read(cx);
        let providers = rules::filter_providers(model.providers(), model.query());
        if providers.is_empty() {
            return if !model.loaded() {
                self.render_loading(cx)
            } else if !model.providers().is_empty() {
                empty(Lucide::Search, t!("rules.providers_no_match"), None).into_any_element()
            } else {
                empty(Lucide::ListTree, t!("rules.providers_empty"), None).into_any_element()
            };
        }
        let now = SystemTime::now();
        let cards: Vec<AnyElement> =
            providers.iter().enumerate().map(|(ix, p)| self.render_card(ix, p, now, cx)).collect();
        div()
            .id("rule-providers")
            .size_full()
            .p_4()
            .overflow_y_scrollbar()
            .child(div().grid().grid_cols(2).gap_3().children(cards))
            .into_any_element()
    }

    fn render_card(&self, ix: usize, provider: &RuleProvider, now: SystemTime, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.read(cx);
        let updating = model.updating(&provider.name);
        let running = app::models(cx).run.read(cx).get().core.is_running();

        let title = h_flex()
            .gap_2()
            .child(Icon::from(Lucide::ListTree).small().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().font_semibold().child(provider.name.clone()))
            .child(Tag::secondary().small().outline().child(provider.vehicle_type.clone()));

        let summary = [
            t!("rules.count", n = provider.rule_count).into_owned(),
            provider.behavior.clone(),
            provider.format.clone(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let updated = provider
            .updated_at
            .and_then(|at| SystemTime::try_from(at).ok())
            .map(|at| SharedString::from(t!("profiles.updated_ago", ago = fmt::ago(at, now))));

        let name = provider.name.clone();
        let model = self.model.clone();
        let update = rules::updatable(provider).then(|| {
            Button::new(("update", ix))
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::RefreshCw))
                .loading_icon(Icon::from(Lucide::RefreshCw))
                .tooltip(SharedString::from(t!("providers.update")))
                .loading(updating)
                .disabled(!running || updating)
                .when(running && !updating, |this| this.cursor_pointer())
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.update_provider(&name, cx)))
        });

        v_flex()
            .id(("provider", ix))
            .p_3()
            .gap_2()
            .min_w_0()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .child(title)
            .child(div().text_xs().text_color(theme.muted_foreground).child(summary))
            .child(
                h_flex()
                    .justify_between()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().min_w_0().truncate().children(updated))
                    .children(update),
            )
            .into_any_element()
    }
}

impl Render for RulesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let run = app::models(cx).run.read(cx).get().clone();
        let running = run.core.is_running();
        let body = if !running {
            not_running(&run.core).into_any_element()
        } else {
            match self.model.read(cx).tab() {
                Tab::Rules => self.render_rules(cx),
                Tab::Providers => self.render_providers(cx),
            }
        };
        v_flex().size_full().child(self.render_header(running, cx)).child(div().flex_1().min_h_0().child(body))
    }
}
