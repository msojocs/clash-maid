//! 连接列表：根据相邻两次快照计算每个连接的速率，并记录最近关闭的连接。

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use cg_mihomo::{Connection, ConnectionsSnapshot};
use chrono::{DateTime, Utc};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{CONNECTIONS_INTERVAL, Connect, Feed, Reset, Source};

/// 保留的已关闭连接数
pub const MAX_CLOSED: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionEntry {
    pub connection: Connection,
    /// 字节/秒；已关闭的连接为 0
    pub upload_speed: u64,
    pub download_speed: u64,
    /// 已关闭的连接：发现它消失的时间
    pub closed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default)]
pub struct ConnectionsView {
    /// 活动连接，新的在前
    pub active: Vec<Arc<ConnectionEntry>>,
    /// 最近关闭的连接，新的在前，最多 [`MAX_CLOSED`] 条
    pub closed: Arc<[Arc<ConnectionEntry>]>,
    pub upload_total: u64,
    pub download_total: u64,
    /// 活动连接的速率之和
    pub upload_speed: u64,
    pub download_speed: u64,
    pub memory: u64,
}

#[derive(Debug, Default)]
pub struct ConnectionsTracker {
    active: HashMap<String, Arc<ConnectionEntry>>,
    closed: VecDeque<Arc<ConnectionEntry>>,
    /// `closed` 的快照，只在有连接关闭时重建
    closed_view: Arc<[Arc<ConnectionEntry>]>,
    /// 上一份快照的时间
    last: Option<Instant>,
}

impl ConnectionsTracker {
    pub fn update(&mut self, snapshot: ConnectionsSnapshot, now: Instant, wall: DateTime<Utc>) -> ConnectionsView {
        let elapsed = self.last.replace(now).map(|last| now.saturating_duration_since(last));
        let mut previous = std::mem::take(&mut self.active);
        let (mut upload_speed, mut download_speed) = (0, 0);
        for connection in snapshot.connections {
            let before = previous.remove(&connection.id);
            // 第一份快照没有参照，速率为 0；之后新出现的连接从 0 算起
            let (up, down) = match elapsed {
                Some(elapsed) => {
                    let (up, down) = before.map_or((0, 0), |b| (b.connection.upload, b.connection.download));
                    (rate(connection.upload, up, elapsed), rate(connection.download, down, elapsed))
                }
                None => (0, 0),
            };
            upload_speed += up;
            download_speed += down;
            let entry = ConnectionEntry { connection, upload_speed: up, download_speed: down, closed_at: None };
            self.active.insert(entry.connection.id.clone(), Arc::new(entry));
        }
        self.close(previous.into_values().collect(), wall);

        let mut active: Vec<_> = self.active.values().cloned().collect();
        active.sort_by(|a, b| newest_first(a, b));
        ConnectionsView {
            active,
            closed: self.closed_view.clone(),
            upload_total: snapshot.upload_total,
            download_total: snapshot.download_total,
            upload_speed,
            download_speed,
            memory: snapshot.memory,
        }
    }

    /// 内核停止：所有活动连接都已关闭
    pub fn close_all(&mut self, wall: DateTime<Utc>) -> ConnectionsView {
        let active = std::mem::take(&mut self.active);
        self.close(active.into_values().collect(), wall);
        self.last = None;
        ConnectionsView { closed: self.closed_view.clone(), ..Default::default() }
    }

    /// 自上次清空以来收到过快照
    pub fn is_live(&self) -> bool {
        self.last.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty() && self.closed.is_empty() && self.last.is_none()
    }

    fn close(&mut self, mut gone: Vec<Arc<ConnectionEntry>>, wall: DateTime<Utc>) {
        if gone.is_empty() {
            return;
        }
        // 逐个放到最前面，所以先放开始得早的
        gone.sort_by(|a, b| newest_first(b, a));
        for entry in gone {
            let mut entry = Arc::unwrap_or_clone(entry);
            (entry.upload_speed, entry.download_speed) = (0, 0);
            entry.closed_at = Some(wall);
            self.closed.push_front(Arc::new(entry));
        }
        self.closed.truncate(MAX_CLOSED);
        self.closed_view = self.closed.iter().cloned().collect();
    }
}

fn newest_first(a: &ConnectionEntry, b: &ConnectionEntry) -> Ordering {
    b.connection.start.cmp(&a.connection.start).then_with(|| a.connection.id.cmp(&b.connection.id))
}

/// 字节/秒
fn rate(current: u64, previous: u64, elapsed: Duration) -> u64 {
    let bytes = u128::from(current.saturating_sub(previous));
    u64::try_from(bytes * 1000 / elapsed.as_millis().max(1)).unwrap_or(u64::MAX)
}

pub(super) struct ConnectionsFeed {
    tracker: ConnectionsTracker,
    tx: watch::Sender<Arc<ConnectionsView>>,
}

impl ConnectionsFeed {
    pub(super) fn new(tx: watch::Sender<Arc<ConnectionsView>>) -> Self {
        Self { tracker: ConnectionsTracker::default(), tx }
    }
}

impl Feed for ConnectionsFeed {
    type Demand = usize;
    type Params = ();
    type Item = ConnectionsSnapshot;

    fn params(count: &usize) -> Option<()> {
        (*count > 0).then_some(())
    }

    fn connect(source: &dyn Source, _: &()) -> Connect<ConnectionsSnapshot> {
        source.connections(CONNECTIONS_INTERVAL)
    }

    fn item(&mut self, snapshot: ConnectionsSnapshot, _: &usize, now: Instant) {
        let view = self.tracker.update(snapshot, now, Utc::now());
        self.tx.send_replace(Arc::new(view));
    }

    fn reset(&mut self, why: Reset, _: &usize) {
        match why {
            Reset::CoreStopped if self.tracker.is_live() => {
                let view = self.tracker.close_all(Utc::now());
                self.tx.send_replace(Arc::new(view));
            }
            Reset::CoreStopped => {}
            // 没人看的时候不记录，之前的已关闭连接也不再有意义
            Reset::Unsubscribed if !self.tracker.is_empty() => {
                self.tracker = ConnectionsTracker::default();
                self.tx.send_replace(Arc::default());
            }
            Reset::Unsubscribed => {}
        }
    }
}
