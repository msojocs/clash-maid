//! 连接页：活动和最近关闭的连接，搜索、排序、关闭单个或全部，点一行看详情（docs/06-ui.md §4）。
//! 数据和界面状态在 [`ConnectionsModel`] 里，切换页面后保留。

use std::sync::Arc;

use cg_core::streams::ConnectionEntry;
use cg_mihomo::ConnMetadata;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    div, px,
};
use jiff::Timestamp;
use rust_i18n::t;

use super::common::{empty, not_running};
use crate::app::columns::TableColumns;
use crate::app::connections::{self, ConnectionsModel, Sort, SortKey, Tab};
use crate::app::{self};
use crate::command::Command;
use crate::fmt;

const TABS: [Tab; 2] = [Tab::Active, Tab::Closed];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Host,
    Network,
    Process,
    Chains,
    Rule,
    DownloadSpeed,
    UploadSpeed,
    Download,
    Upload,
    Duration,
    ClosedAt,
    Source,
    Destination,
    Close,
}

const ACTIVE: &[Col] = &[
    Col::Host,
    Col::Network,
    Col::Process,
    Col::Chains,
    Col::Rule,
    Col::DownloadSpeed,
    Col::UploadSpeed,
    Col::Download,
    Col::Upload,
    Col::Duration,
    Col::Source,
    Col::Destination,
    Col::Close,
];

const CLOSED: &[Col] = &[
    Col::Host,
    Col::Network,
    Col::Process,
    Col::Chains,
    Col::Rule,
    Col::Download,
    Col::Upload,
    Col::Duration,
    Col::ClosedAt,
    Col::Source,
    Col::Destination,
];

fn columns(tab: Tab) -> &'static [Col] {
    match tab {
        Tab::Active => ACTIVE,
        Tab::Closed => CLOSED,
    }
}

/// 标签页的列去掉隐藏的
fn visible_columns(tab: Tab, layout: &TableColumns) -> Vec<Col> {
    columns(tab).iter().copied().filter(|col| !col.can_hide() || !layout.is_hidden(col.key())).collect()
}

impl Col {
    fn key(self) -> &'static str {
        match self {
            Col::Host => "host",
            Col::Network => "network",
            Col::Process => "process",
            Col::Chains => "chains",
            Col::Rule => "rule",
            Col::DownloadSpeed => "download_speed",
            Col::UploadSpeed => "upload_speed",
            Col::Download => "download",
            Col::Upload => "upload",
            Col::Duration => "duration",
            Col::ClosedAt => "closed_at",
            Col::Source => "source",
            Col::Destination => "destination",
            Col::Close => "close",
        }
    }

    fn width(self) -> f32 {
        match self {
            Col::Host => 240.,
            Col::Network => 110.,
            Col::Process => 120.,
            Col::Chains => 200.,
            Col::Rule => 180.,
            Col::DownloadSpeed | Col::UploadSpeed => 100.,
            Col::Download | Col::Upload => 90.,
            Col::Duration | Col::ClosedAt => 80.,
            Col::Source => 150.,
            Col::Destination => 130.,
            Col::Close => 44.,
        }
    }

    /// 主机和关闭按钮总是显示
    fn can_hide(self) -> bool {
        !matches!(self, Col::Host | Col::Close)
    }

    fn sort_key(self) -> Option<SortKey> {
        Some(match self {
            Col::Host => SortKey::Host,
            Col::Process => SortKey::Process,
            Col::Chains => SortKey::Chains,
            Col::Rule => SortKey::Rule,
            Col::DownloadSpeed => SortKey::DownloadSpeed,
            Col::UploadSpeed => SortKey::UploadSpeed,
            Col::Download => SortKey::Download,
            Col::Upload => SortKey::Upload,
            Col::Duration => SortKey::Duration,
            _ => return None,
        })
    }

    fn right_aligned(self) -> bool {
        matches!(
            self,
            Col::DownloadSpeed | Col::UploadSpeed | Col::Download | Col::Upload | Col::Duration | Col::ClosedAt
        )
    }

    fn title(self) -> SharedString {
        match self {
            Col::Close => SharedString::default(),
            col => t!(format!("connections.col.{}", col.key())).into(),
        }
    }

    fn text(self, entry: &ConnectionEntry, now: Timestamp) -> String {
        let c = &entry.connection;
        let m = &c.metadata;
        match self {
            Col::Host => addr(m.target(), m.destination_port),
            Col::Network => network(m),
            Col::Process => m.process.clone(),
            Col::Chains => chains(&c.chains),
            Col::Rule => rule(&c.rule, &c.rule_payload),
            Col::DownloadSpeed => fmt::speed(entry.download_speed),
            Col::UploadSpeed => fmt::speed(entry.upload_speed),
            Col::Download => fmt::bytes(c.download),
            Col::Upload => fmt::bytes(c.upload),
            Col::Duration => fmt::duration(connections::duration(entry, now)),
            Col::ClosedAt => entry.closed_at.map(|t| fmt::local_time(t, "%H:%M:%S")).unwrap_or_default(),
            Col::Source => addr(&m.source_ip, m.source_port),
            Col::Destination => m.destination_ip.clone(),
            Col::Close => String::new(),
        }
    }
}

/// IPv6 地址加上方括号
fn addr(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

fn network(m: &ConnMetadata) -> String {
    format!("{} / {}", m.network.to_uppercase(), m.kind)
}

/// 内核给的链路从最终的节点开始，显示时从最外层的组开始
fn chains(chains: &[String]) -> String {
    chains.iter().rev().map(String::as_str).collect::<Vec<_>>().join(" → ")
}

fn rule(rule: &str, payload: &str) -> String {
    if payload.is_empty() { rule.to_owned() } else { format!("{rule},{payload}") }
}

struct ConnectionsTable {
    model: Entity<ConnectionsModel>,
    page: WeakEntity<ConnectionsPage>,
    /// 当前标签页显示的列
    cols: Vec<Col>,
    /// 详情里打开的连接
    selected: Option<String>,
}

impl ConnectionsTable {
    fn cols(&self) -> &[Col] {
        &self.cols
    }

    fn entry(&self, row_ix: usize, cx: &App) -> Option<Arc<ConnectionEntry>> {
        self.model.read(cx).rows().get(row_ix).cloned()
    }
}

impl TableDelegate for ConnectionsTable {
    fn columns_count(&self, _: &App) -> usize {
        self.cols().len()
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.model.read(cx).rows().len()
    }

    fn column(&self, col_ix: usize, cx: &App) -> Column {
        let col = self.cols()[col_ix];
        let model = self.model.read(cx);
        let width = model.columns().width(col.key()).unwrap_or(px(col.width()));
        let column = Column::new(col.key(), col.title()).width(width).movable(false);
        let column = match col.sort_key() {
            Some(key) => match model.sort() {
                Some(sort) if sort.key == key && sort.descending => column.descending(),
                Some(sort) if sort.key == key => column.ascending(),
                _ => column.sortable(),
            },
            None => column,
        };
        match col {
            Col::Close => column.fixed_right().resizable(false).text_center(),
            col if col.right_aligned() => column.text_right(),
            _ => column,
        }
    }

    fn perform_sort(&mut self, col_ix: usize, sort: ColumnSort, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let Some(key) = self.cols().get(col_ix).and_then(|col| col.sort_key()) else {
            return;
        };
        let sort = match sort {
            ColumnSort::Default => None,
            ColumnSort::Descending => Some(Sort { key, descending: true }),
            ColumnSort::Ascending => Some(Sort { key, descending: false }),
        };
        self.model.update(cx, |model, cx| model.set_sort(sort, cx));
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let row = div().id(("row", row_ix));
        // 填满表格的空行也走这里
        let Some(entry) = self.entry(row_ix, cx) else {
            return row;
        };
        let id = entry.connection.id.clone();
        let selected = self.selected.as_ref() == Some(&id);
        let page = self.page.clone();
        row.when(selected, |this| this.bg(cx.theme().table_active)).on_click(move |_, window, cx| {
            let _ = page.update(cx, |page, cx| page.open_detail(&id, window, cx));
        })
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(entry) = self.entry(row_ix, cx) else {
            return div().into_any_element();
        };
        match self.cols()[col_ix] {
            Col::Close => {
                let id = entry.connection.id.clone();
                Button::new(("close", row_ix))
                    .ghost()
                    .xsmall()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::X))
                    .tooltip(SharedString::from(t!("connections.close")))
                    .on_click(move |_, _, cx| {
                        // 不要同时打开详情
                        cx.stop_propagation();
                        app::close_connection(id.clone(), cx);
                    })
                    .into_any_element()
            }
            col => div().w_full().truncate().child(col.text(&entry, Timestamp::now())).into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        let entry = self.entry(row_ix, cx)?;
        let col = *self.cols().get(col_ix)?;
        (col != Col::Close).then(|| col.text(&entry, Timestamp::now()).into())
    }
}

pub struct ConnectionsPage {
    model: Entity<ConnectionsModel>,
    table: Entity<TableState<ConnectionsTable>>,
    search: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl ConnectionsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let model = models.connections.clone();
        model.update(cx, |model, cx| model.acquire(cx));
        cx.on_release(|this, cx| this.model.update(cx, |model, _| model.release())).detach();

        let (cols, query) = {
            let model = model.read(cx);
            (visible_columns(model.tab(), model.columns()), model.query().to_owned())
        };
        let delegate = ConnectionsTable { model: model.clone(), page: cx.weak_entity(), cols, selected: None };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_movable(false).row_selectable(false));
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("connections.search")).default_value(query));
        let subscriptions = vec![
            cx.observe(&model, |this, _, cx| this.sync(cx)),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.subscribe(&table, |this, table, event: &TableEvent, cx| {
                if let TableEvent::ColumnWidthsChanged(widths) = event {
                    let cols = table.read(cx).delegate().cols();
                    let widths: Vec<_> =
                        cols.iter().zip(widths).map(|(col, width)| (col.key(), *width, px(col.width()))).collect();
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

    /// 连接每秒更新一次
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.sync_columns(false, cx);
        cx.notify();
    }

    /// 换了标签页、显示或隐藏了列时换一套列；`force` 用于列宽变了的时候
    fn sync_columns(&mut self, force: bool, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let cols = visible_columns(model.tab(), model.columns());
        self.table.update(cx, |table, cx| {
            if force || table.delegate().cols != cols {
                table.delegate_mut().cols = cols;
                table.refresh(cx);
            }
            cx.notify();
        });
    }

    fn toggle_column(&mut self, col: Col, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| {
            let hide = !model.columns().is_hidden(col.key());
            // 排序的列藏起来就看不出是按什么排的了
            if hide && col.sort_key().is_some_and(|key| model.sort().is_some_and(|sort| sort.key == key)) {
                model.set_sort(None, cx);
            }
            model.update_columns(|columns| columns.set_hidden(col.key(), hide), cx);
        });
        self.sync_columns(false, cx);
    }

    fn reset_columns(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| model.update_columns(TableColumns::reset, cx));
        self.sync_columns(true, cx);
    }

    /// 选择显示哪些列，恢复默认的列宽
    fn columns_menu(&self, tab: Tab, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.weak_entity();
        let model = self.model.clone();
        Button::new("columns")
            .small()
            .ghost()
            .cursor_pointer()
            .icon(Icon::from(Lucide::Columns3Cog))
            .tooltip(SharedString::from(t!("connections.columns")))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                let layout = model.read(cx).columns();
                let is_default = layout.is_default();
                let menu = columns(tab).iter().filter(|col| col.can_hide()).fold(menu, |menu, &col| {
                    let page = page.clone();
                    menu.item(PopupMenuItem::new(col.title()).checked(!layout.is_hidden(col.key())).on_click(
                        move |_, _, cx| {
                            let _ = page.update(cx, |page, cx| page.toggle_column(col, cx));
                        },
                    ))
                });
                let page = page.clone();
                menu.separator().item(
                    PopupMenuItem::new(SharedString::from(t!("connections.reset_columns")))
                        .icon(Icon::from(Lucide::RotateCcw))
                        .disabled(is_default)
                        .on_click(move |_, _, cx| {
                            let _ = page.update(cx, |page, cx| page.reset_columns(cx));
                        }),
                )
            })
    }

    fn open_detail(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.model.read(cx).find(id).cloned() else {
            return;
        };
        self.table.update(cx, |table, cx| {
            table.delegate_mut().selected = Some(id.to_owned());
            cx.notify();
        });
        let model = self.model.clone();
        let detail = cx.new(|cx| ConnectionDetail::new(model, entry, cx));
        let table = self.table.downgrade();
        window.open_sheet(cx, move |sheet, _, _| {
            let table = table.clone();
            sheet
                .title(SharedString::from(t!("connections.detail.title")))
                .size(px(440.))
                .child(detail.clone())
                .on_close(move |_, _, cx| {
                    let _ = table.update(cx, |table, cx| {
                        table.delegate_mut().selected = None;
                        cx.notify();
                    });
                })
        });
    }

    fn render_header(&self, running: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let view = model.view();
        let tab = model.tab();
        let counts = [view.active.len(), view.closed.len()];
        let buttons = TABS.iter().zip(counts).map(|(&t, n)| {
            let label = match t {
                Tab::Active => t!("connections.active", n = n),
                Tab::Closed => t!("connections.closed", n = n),
            };
            Button::new(t.key()).cursor_pointer().label(SharedString::from(label)).selected(tab == t)
        });
        let totals = running.then(|| {
            let down = format!("{} · {}", fmt::speed(view.download_speed), fmt::bytes(view.download_total));
            let up = format!("{} · {}", fmt::speed(view.upload_speed), fmt::bytes(view.upload_total));
            h_flex()
                .gap_1()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::from(Lucide::ArrowDown).xsmall())
                .child(down)
                .child(Icon::from(Lucide::ArrowUp).xsmall().ml_2())
                .child(up)
        });
        let none_active = view.active.is_empty();
        let model = self.model.clone();
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(ButtonGroup::new("tab").outline().compact().small().children(buttons).on_click(
                move |selected: &Vec<usize>, _, cx| {
                    if let Some(&ix) = selected.first() {
                        model.update(cx, |model, cx| model.set_tab(TABS[ix], cx));
                    }
                },
            ))
            .child(
                div()
                    .w(px(240.))
                    .child(Input::new(&self.search).small().prefix(Icon::from(Lucide::Search).small()).cleanable(true)),
            )
            .child(div().flex_1())
            .children(totals)
            .child(self.columns_menu(tab, cx))
            .when(tab == Tab::Active, |this| {
                this.child(
                    Button::new("close-all")
                        .small()
                        .ghost()
                        .icon(Icon::from(Lucide::X))
                        .label(SharedString::from(t!("connections.close_all")))
                        .disabled(!running || none_active)
                        .when(running && !none_active, |this| this.cursor_pointer())
                        .on_click(|_, _, cx| app::run(Command::CloseAllConnections, cx)),
                )
            })
    }
}

impl Tab {
    fn key(self) -> &'static str {
        match self {
            Tab::Active => "active",
            Tab::Closed => "closed",
        }
    }
}

impl Render for ConnectionsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let run = app::models(cx).run.read(cx).get().clone();
        let running = run.core.is_running();
        let model = self.model.read(cx);
        let tab = model.tab();
        let body = if !model.rows().is_empty() {
            DataTable::new(&self.table).small().into_any_element()
        } else if tab == Tab::Active && !running {
            not_running(&run.core).into_any_element()
        } else if !model.query().trim().is_empty() {
            empty(Lucide::Search, t!("connections.no_match"), None).into_any_element()
        } else if tab == Tab::Active {
            empty(Lucide::Cable, t!("connections.empty_active"), None).into_any_element()
        } else {
            empty(Lucide::Cable, t!("connections.empty_closed"), None).into_any_element()
        };
        v_flex().size_full().child(self.render_header(running, cx)).child(div().flex_1().min_h_0().child(body))
    }
}

/// 详情抽屉的内容，跟着连接的更新刷新
struct ConnectionDetail {
    model: Entity<ConnectionsModel>,
    /// 最后一次看到的样子：关闭后挤出列表也还能看
    entry: Arc<ConnectionEntry>,
    _subscription: Subscription,
}

impl ConnectionDetail {
    fn new(model: Entity<ConnectionsModel>, entry: Arc<ConnectionEntry>, cx: &mut Context<Self>) -> Self {
        // 抽屉开着时离开连接页，也要继续更新
        model.update(cx, |model, cx| model.acquire(cx));
        cx.on_release(|this, cx| this.model.update(cx, |model, _| model.release())).detach();
        let subscription = cx.observe(&model, |this, model, cx| {
            if let Some(entry) = model.read(cx).find(&this.entry.connection.id)
                && !Arc::ptr_eq(entry, &this.entry)
            {
                this.entry = entry.clone();
                cx.notify();
            }
        });
        Self { model, entry, _subscription: subscription }
    }
}

impl Render for ConnectionDetail {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entry = &self.entry;
        let c = &entry.connection;
        let m = &c.metadata;
        let now = Timestamp::now();
        let closed = entry.closed_at.is_some();
        let theme = cx.theme();

        let inbound = match (m.inbound_name.is_empty(), m.inbound_ip.is_empty()) {
            (_, true) => m.inbound_name.clone(),
            (true, false) => addr(&m.inbound_ip, m.inbound_port),
            (false, false) => format!("{} ({})", m.inbound_name, addr(&m.inbound_ip, m.inbound_port)),
        };
        let inbound = if m.inbound_user.is_empty() { inbound } else { format!("{inbound} · {}", m.inbound_user) };
        let destination =
            if m.destination_ip.is_empty() { String::new() } else { addr(&m.destination_ip, m.destination_port) };
        let traffic = format!("↓ {}   ↑ {}", fmt::bytes(c.download), fmt::bytes(c.upload));
        let speed =
            (!closed).then(|| format!("↓ {}   ↑ {}", fmt::speed(entry.download_speed), fmt::speed(entry.upload_speed)));
        let items = [
            ("col.host", addr(m.target(), m.destination_port)),
            ("col.network", network(m)),
            ("detail.inbound", inbound),
            ("col.source", addr(&m.source_ip, m.source_port)),
            ("detail.destination", destination),
            ("detail.geoip", m.destination_geo_ip.join(", ")),
            ("detail.asn", m.destination_ip_asn.clone()),
            ("col.process", m.process.clone()),
            ("detail.process_path", m.process_path.clone()),
            ("detail.uid", if m.uid == 0 { String::new() } else { m.uid.to_string() }),
            ("col.rule", rule(&c.rule, &c.rule_payload)),
            ("col.chains", chains(&c.chains)),
            ("detail.special_proxy", m.special_proxy.clone()),
            ("detail.special_rules", m.special_rules.clone()),
            ("detail.dns_mode", m.dns_mode.clone()),
            ("detail.sniff_host", m.sniff_host.clone()),
            ("detail.remote", m.remote_destination.clone()),
            ("detail.dscp", if m.dscp == 0 { String::new() } else { m.dscp.to_string() }),
            ("detail.traffic", traffic),
            ("detail.speed", speed.unwrap_or_default()),
            ("detail.start", fmt::local_time(c.start, "%Y-%m-%d %H:%M:%S")),
            ("col.duration", fmt::duration(connections::duration(entry, now))),
            ("col.closed_at", entry.closed_at.map(|t| fmt::local_time(t, "%Y-%m-%d %H:%M:%S")).unwrap_or_default()),
            ("detail.id", c.id.clone()),
        ];
        let list = items
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .fold(DescriptionList::new().columns(1).label_width(px(100.)), |list, (key, value)| {
                list.item(SharedString::from(t!(format!("connections.{key}"))), value, 1)
            });

        let (status, color) = if closed {
            (t!("connections.detail.closed"), theme.muted_foreground)
        } else {
            (t!("connections.detail.active"), theme.success)
        };
        let id = c.id.clone();
        v_flex()
            .gap_3()
            .pb_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().size_2().rounded_full().bg(color))
                            .child(SharedString::from(status)),
                    )
                    .when(!closed, |this| {
                        this.child(
                            Button::new("close-connection")
                                .small()
                                .outline()
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::X))
                                .label(SharedString::from(t!("connections.close")))
                                .on_click(move |_, _, cx| app::close_connection(id.clone(), cx)),
                        )
                    }),
            )
            .child(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_cells() {
        assert_eq!(addr("example.com", 443), "example.com:443");
        assert_eq!(addr("2001:db8::1", 53), "[2001:db8::1]:53");
        assert_eq!(chains(&["HK 01".into(), "Auto".into(), "Proxy".into()]), "Proxy → Auto → HK 01");
        assert_eq!(chains(&[]), "");
        assert_eq!(rule("DomainSuffix", "example.com"), "DomainSuffix,example.com");
        assert_eq!(rule("Match", ""), "Match");
    }
}
