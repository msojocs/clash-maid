//! 连接页的数据（docs/06-ui.md §5）：内核的连接列表，以及标签页、搜索、排序、列宽这些界面状态。
//! 放在全局，切换页面后还在；只在有页面查看时订阅。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use cg_core::AppCore;
use cg_core::streams::{ConnectionEntry, ConnectionsView};
use chrono::{DateTime, Utc};
use gpui_kit::{App, AppContext as _, Context, Entity, Pixels, SharedString, Task};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Active,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Host,
    Process,
    Chains,
    Rule,
    DownloadSpeed,
    UploadSpeed,
    Download,
    Upload,
    Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

pub struct ConnectionsModel {
    core: AppCore,
    view: Arc<ConnectionsView>,
    tab: Tab,
    query: String,
    sort: Option<Sort>,
    /// 当前标签页筛选、排序之后的连接
    rows: Vec<Arc<ConnectionEntry>>,
    /// 拖动调整过的列宽，按列的 key
    widths: HashMap<SharedString, Pixels>,
    viewers: usize,
    /// 持有连接订阅，drop 时释放
    pump: Option<Task<()>>,
}

impl ConnectionsModel {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self {
            core: core.clone(),
            view: Arc::default(),
            tab: Tab::default(),
            query: String::new(),
            sort: None,
            rows: Vec::new(),
            widths: HashMap::new(),
            viewers: 0,
            pump: None,
        })
    }

    pub fn view(&self) -> &ConnectionsView {
        &self.view
    }

    pub fn rows(&self) -> &[Arc<ConnectionEntry>] {
        &self.rows
    }

    /// 活动的或最近关闭的连接
    pub fn find(&self, id: &str) -> Option<&Arc<ConnectionEntry>> {
        self.view.active.iter().chain(self.view.closed.iter()).find(|e| e.connection.id == id)
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        // 已关闭的连接没有速度这一列
        if tab == Tab::Closed
            && self.sort.is_some_and(|s| matches!(s.key, SortKey::DownloadSpeed | SortKey::UploadSpeed))
        {
            self.sort = None;
        }
        self.rearrange(cx);
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        self.rearrange(cx);
    }

    pub fn sort(&self) -> Option<Sort> {
        self.sort
    }

    pub fn set_sort(&mut self, sort: Option<Sort>, cx: &mut Context<Self>) {
        self.sort = sort;
        self.rearrange(cx);
    }

    pub fn width(&self, key: &str) -> Option<Pixels> {
        self.widths.get(key).copied()
    }

    pub fn set_widths(&mut self, widths: impl IntoIterator<Item = (SharedString, Pixels)>) {
        self.widths.extend(widths);
    }

    /// 页面打开时调用，与 [`Self::release`] 成对
    pub fn acquire(&mut self, cx: &mut Context<Self>) {
        self.viewers += 1;
        if self.viewers == 1 {
            self.subscribe(cx);
        }
    }

    pub fn release(&mut self) {
        self.viewers = self.viewers.saturating_sub(1);
        if self.viewers == 0 {
            self.pump = None;
        }
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let mut rx = self.core.streams().connections();
        self.pump = Some(cx.spawn(async move |this, cx| {
            loop {
                let view = rx.borrow_and_update().clone();
                if this.update(cx, |this, cx| this.receive(view, cx)).is_err() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }));
    }

    fn receive(&mut self, view: Arc<ConnectionsView>, cx: &mut Context<Self>) {
        self.view = view;
        self.rearrange(cx);
    }

    fn rearrange(&mut self, cx: &mut Context<Self>) {
        let entries = match self.tab {
            Tab::Active => &self.view.active[..],
            Tab::Closed => &self.view.closed[..],
        };
        self.rows = arrange(entries, &self.query, self.sort, Utc::now());
        cx.notify();
    }
}

/// 已经持续的秒数；关闭的连接算到关闭为止
pub fn duration(entry: &ConnectionEntry, now: DateTime<Utc>) -> u64 {
    let end = entry.closed_at.unwrap_or(now);
    u64::try_from((end - entry.connection.start).num_seconds()).unwrap_or(0)
}

/// 按搜索词（不区分大小写）筛选，再排序。没有排序或者相等时保持原来的顺序，即新的在前
pub fn arrange(
    entries: &[Arc<ConnectionEntry>],
    query: &str,
    sort: Option<Sort>,
    now: DateTime<Utc>,
) -> Vec<Arc<ConnectionEntry>> {
    let query = query.trim().to_lowercase();
    let mut rows: Vec<_> = entries.iter().filter(|e| query.is_empty() || matches(e, &query)).cloned().collect();
    if let Some(sort) = sort {
        rows.sort_by(|a, b| {
            let ordering = compare(a, b, sort.key, now);
            if sort.descending { ordering.reverse() } else { ordering }
        });
    }
    rows
}

fn matches(entry: &ConnectionEntry, query: &str) -> bool {
    let c = &entry.connection;
    let m = &c.metadata;
    [m.target(), &m.destination_ip, &m.source_ip, &m.process, &m.network, &m.kind, &c.rule, &c.rule_payload]
        .into_iter()
        .chain(c.chains.iter().map(String::as_str))
        .any(|field| field.to_lowercase().contains(query))
}

fn compare(a: &ConnectionEntry, b: &ConnectionEntry, key: SortKey, now: DateTime<Utc>) -> Ordering {
    let (x, y) = (&a.connection, &b.connection);
    match key {
        SortKey::Host => x.metadata.target().cmp(y.metadata.target()),
        SortKey::Process => x.metadata.process.cmp(&y.metadata.process),
        // 从最外层的组开始比
        SortKey::Chains => x.chains.iter().rev().cmp(y.chains.iter().rev()),
        SortKey::Rule => (&x.rule, &x.rule_payload).cmp(&(&y.rule, &y.rule_payload)),
        SortKey::DownloadSpeed => a.download_speed.cmp(&b.download_speed),
        SortKey::UploadSpeed => a.upload_speed.cmp(&b.upload_speed),
        SortKey::Download => x.download.cmp(&y.download),
        SortKey::Upload => x.upload.cmp(&y.upload),
        SortKey::Duration => duration(a, now).cmp(&duration(b, now)),
    }
}

#[cfg(test)]
mod tests {
    use cg_mihomo::{ConnMetadata, Connection};
    use chrono::TimeZone as _;

    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    fn entry(id: &str, host: &str, process: &str, download: u64, start: i64) -> Arc<ConnectionEntry> {
        Arc::new(ConnectionEntry {
            connection: Connection {
                id: id.into(),
                metadata: ConnMetadata { host: host.into(), process: process.into(), ..Default::default() },
                upload: 0,
                download,
                start: at(start),
                chains: vec!["HK 01".into(), "Proxy".into()],
                provider_chains: Vec::new(),
                rule: "Match".into(),
                rule_payload: String::new(),
            },
            upload_speed: 0,
            download_speed: 0,
            closed_at: None,
        })
    }

    fn ids(rows: &[Arc<ConnectionEntry>]) -> Vec<&str> {
        rows.iter().map(|e| e.connection.id.as_str()).collect()
    }

    #[test]
    fn filters_case_insensitively() {
        let entries = [
            entry("a", "Example.com", "curl", 0, 0),
            entry("b", "test.org", "Firefox", 0, 0),
            entry("c", "", "", 0, 0),
        ];
        assert_eq!(ids(&arrange(&entries, "", None, at(0))), ["a", "b", "c"]);
        assert_eq!(ids(&arrange(&entries, " example ", None, at(0))), ["a"]);
        assert_eq!(ids(&arrange(&entries, "FIREFOX", None, at(0))), ["b"]);
        // 链路和规则也能搜
        assert_eq!(ids(&arrange(&entries, "hk 01", None, at(0))), ["a", "b", "c"]);
        assert!(arrange(&entries, "nothing", None, at(0)).is_empty());
    }

    #[test]
    fn sorts_stably() {
        let entries = [entry("a", "b.com", "", 10, 0), entry("b", "a.com", "", 30, 0), entry("c", "c.com", "", 10, 0)];
        let by = |key, descending| Some(Sort { key, descending });
        assert_eq!(ids(&arrange(&entries, "", by(SortKey::Download, true), at(0))), ["b", "a", "c"]);
        assert_eq!(ids(&arrange(&entries, "", by(SortKey::Download, false), at(0))), ["a", "c", "b"]);
        assert_eq!(ids(&arrange(&entries, "", by(SortKey::Host, false), at(0))), ["b", "a", "c"]);
    }

    #[test]
    fn closed_connections_end_when_closed() {
        let open = entry("a", "", "", 0, 0);
        let mut closed = ConnectionEntry::clone(&entry("b", "", "", 0, 0));
        closed.closed_at = Some(at(5));
        assert_eq!(duration(&open, at(60)), 60);
        assert_eq!(duration(&closed, at(60)), 5);
        // 时钟回拨
        assert_eq!(duration(&open, at(-10)), 0);

        let entries = [open, Arc::new(closed)];
        let sort = Some(Sort { key: SortKey::Duration, descending: true });
        assert_eq!(ids(&arrange(&entries, "", sort, at(60))), ["a", "b"]);
    }
}
