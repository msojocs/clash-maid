//! 实时流（docs/02-core.md §9）：流量常驻，内存、连接、日志按订阅引用计数。
//!
//! 每个流由一个驱动任务负责：内核在运行且有订阅者时连接，断线后退避重连，
//! 内核停止时断开并清空数据；最后一个订阅释放 5 秒后才断开，避免切换页面时反复重连。

mod connections;
mod logs;

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cg_mihomo::{ConnectionsSnapshot, EventStream, LogLevel, LogMessage, Memory, MihomoClient, Traffic};
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use self::connections::ConnectionsFeed;
pub use self::connections::{ConnectionEntry, ConnectionsTracker, ConnectionsView, MAX_CLOSED};
pub use self::logs::{LogBatch, LogEntry};
use self::logs::{LogSink, LogsFeed};
use crate::core::manager::RunState;

/// 最后一个订阅释放后保持连接的时间
const GRACE: Duration = Duration::from_secs(5);
const BACKOFF_MIN: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// 连接快照的推送间隔
pub const CONNECTIONS_INTERVAL: Duration = Duration::from_secs(1);

type Connect<T> = BoxFuture<'static, cg_mihomo::Result<EventStream<T>>>;

/// 实时流的来源。测试中用假的实现代替内核。
pub trait Source: Send + Sync + 'static {
    fn traffic(&self) -> Connect<Traffic>;
    fn memory(&self) -> Connect<Memory>;
    fn connections(&self, interval: Duration) -> Connect<ConnectionsSnapshot>;
    fn logs(&self, level: LogLevel) -> Connect<LogMessage>;
}

impl Source for MihomoClient {
    fn traffic(&self) -> Connect<Traffic> {
        let client = self.clone();
        Box::pin(async move { client.traffic().await })
    }

    fn memory(&self) -> Connect<Memory> {
        let client = self.clone();
        Box::pin(async move { client.memory().await })
    }

    fn connections(&self, interval: Duration) -> Connect<ConnectionsSnapshot> {
        let client = self.clone();
        Box::pin(async move { client.connections_stream(interval).await })
    }

    fn logs(&self, level: LogLevel) -> Connect<LogMessage> {
        let client = self.clone();
        Box::pin(async move { client.logs(level).await })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Traffic,
    Memory,
    Connections,
    Logs,
}

impl StreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Traffic => "traffic",
            Self::Memory => "memory",
            Self::Connections => "connections",
            Self::Logs => "logs",
        }
    }
}

/// 流的连接状态，界面据此显示“重新连接中”
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LinkState {
    /// 没有订阅者，或者内核没有运行
    #[default]
    Idle,
    Connecting,
    Connected,
    /// 断线或连接失败，等待重连
    Retrying {
        attempt: u32,
        error: String,
    },
}

/// 引用计数的订阅：drop 时释放
pub struct Subscription<T> {
    value: T,
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl<T> Subscription<T> {
    pub(crate) fn new(value: T, release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self { value, release: Some(Box::new(release)) }
    }
}

impl<T> Deref for Subscription<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Subscription<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for Subscription<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Subscription").field(&self.value).finish()
    }
}

/// 所有句柄和订阅都释放后，驱动任务退出
#[derive(Clone)]
pub struct StreamHub {
    inner: Arc<Inner>,
}

struct Inner {
    traffic: watch::Receiver<Traffic>,
    memory: Counted<watch::Receiver<Memory>>,
    connections: Counted<watch::Receiver<Arc<ConnectionsView>>>,
    logs: watch::Sender<Vec<LogSink>>,
    next_sink: AtomicU64,
    /// 按 StreamKind 的顺序
    links: [watch::Receiver<LinkState>; 4],
    wake: watch::Sender<u64>,
    /// 流量的需求一直存在；发送端随 hub 释放，驱动任务随之退出
    _traffic: watch::Sender<()>,
}

/// 订阅者计数和要分发出去的接收端
struct Counted<T> {
    value: T,
    demand: watch::Sender<usize>,
}

impl StreamHub {
    pub fn new(rt: &Handle, source: Arc<dyn Source>, core: watch::Receiver<Arc<RunState>>) -> Self {
        let (wake, wake_rx) = watch::channel(0);
        let spawner = Spawner { rt, source, core, wake: wake_rx };

        let (traffic_tx, traffic) = watch::channel(Traffic::default());
        let (traffic_demand, demand) = watch::channel(());
        let traffic_link = spawner.spawn(StreamKind::Traffic, demand, TrafficFeed(traffic_tx));

        let (memory_tx, memory) = watch::channel(Memory::default());
        let (memory_demand, demand) = watch::channel(0);
        let memory_link = spawner.spawn(StreamKind::Memory, demand, MemoryFeed(memory_tx));

        let (connections_tx, connections) = watch::channel(Arc::default());
        let (connections_demand, demand) = watch::channel(0);
        let connections_link = spawner.spawn(StreamKind::Connections, demand, ConnectionsFeed::new(connections_tx));

        let (logs, demand) = watch::channel(Vec::new());
        let logs_link = spawner.spawn(StreamKind::Logs, demand, LogsFeed::default());

        Self {
            inner: Arc::new(Inner {
                traffic,
                memory: Counted { value: memory, demand: memory_demand },
                connections: Counted { value: connections, demand: connections_demand },
                logs,
                next_sink: AtomicU64::new(0),
                links: [traffic_link, memory_link, connections_link, logs_link],
                wake,
                _traffic: traffic_demand,
            }),
        }
    }

    /// 当前速率和累计流量。常驻，内核不在运行时为零。
    pub fn traffic(&self) -> watch::Receiver<Traffic> {
        self.inner.traffic.clone()
    }

    pub fn memory(&self) -> Subscription<watch::Receiver<Memory>> {
        self.acquire(|inner| &inner.memory)
    }

    pub fn connections(&self) -> Subscription<watch::Receiver<Arc<ConnectionsView>>> {
        self.acquire(|inner| &inner.connections)
    }

    /// 不低于 `level` 的日志，合并成批推送。各订阅的级别不同时按最详细的级别连接，再分别过滤。
    pub fn logs(&self, level: LogLevel) -> Subscription<mpsc::Receiver<LogBatch>> {
        let (tx, rx) = mpsc::channel(logs::CHANNEL_CAPACITY);
        let id = self.inner.next_sink.fetch_add(1, Ordering::Relaxed);
        self.inner.logs.send_modify(|sinks| sinks.push(LogSink { id, level, tx }));
        let inner = self.inner.clone();
        Subscription::new(rx, move || inner.logs.send_modify(|sinks| sinks.retain(|s| s.id != id)))
    }

    pub fn link(&self, kind: StreamKind) -> watch::Receiver<LinkState> {
        self.inner.links[kind as usize].clone()
    }

    /// 立即重连所有已连接的流。系统唤醒后调用：睡眠前的连接可能已经半开。
    pub fn reconnect(&self) {
        self.inner.wake.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn acquire<T: Clone + 'static>(&self, slot: fn(&Inner) -> &Counted<T>) -> Subscription<T> {
        let counted = slot(&self.inner);
        counted.demand.send_modify(|n| *n += 1);
        let inner = self.inner.clone();
        Subscription::new(counted.value.clone(), move || slot(&inner).demand.send_modify(|n| *n -= 1))
    }
}

struct Spawner<'a> {
    rt: &'a Handle,
    source: Arc<dyn Source>,
    core: watch::Receiver<Arc<RunState>>,
    wake: watch::Receiver<u64>,
}

impl Spawner<'_> {
    fn spawn<F: Feed>(
        &self,
        kind: StreamKind,
        demand: watch::Receiver<F::Demand>,
        feed: F,
    ) -> watch::Receiver<LinkState> {
        let (link, rx) = watch::channel(LinkState::Idle);
        let driver = Driver {
            kind,
            feed,
            source: self.source.clone(),
            core: self.core.clone(),
            demand,
            wake: self.wake.clone(),
            link,
        };
        self.rt.spawn(driver.run());
        rx
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reset {
    CoreStopped,
    Unsubscribed,
}

/// 一个流的数据处理：驱动任务负责连接，Feed 负责把收到的数据发布出去
trait Feed: Send + 'static {
    /// 订阅者的需求，由 hub 修改
    type Demand: Send + Sync + 'static;
    /// 连接参数，变化时重连
    type Params: Clone + PartialEq + Send + Sync + 'static;
    type Item: Send + 'static;

    /// None 表示没有订阅者
    fn params(demand: &Self::Demand) -> Option<Self::Params>;
    fn connect(source: &dyn Source, params: &Self::Params) -> Connect<Self::Item>;
    fn item(&mut self, item: Self::Item, demand: &Self::Demand, now: Instant);
    /// 断线，稍后重连
    fn lost(&mut self, _demand: &Self::Demand) {}
    /// 断开，不再重连
    fn reset(&mut self, why: Reset, demand: &Self::Demand);
    fn flush_at(&self) -> Option<Instant> {
        None
    }
    fn flush(&mut self, _demand: &Self::Demand, _now: Instant) {}
}

enum End {
    /// 断线或连接失败；连接收到过数据或者持续了一段时间时为 healthy
    Lost { error: String, healthy: bool },
    /// 内核停止、没有订阅者、参数变化或要求重连：回到等待
    Done,
    /// hub 或内核管理器已释放
    Shutdown,
}

struct Driver<F: Feed> {
    kind: StreamKind,
    feed: F,
    source: Arc<dyn Source>,
    core: watch::Receiver<Arc<RunState>>,
    demand: watch::Receiver<F::Demand>,
    wake: watch::Receiver<u64>,
    link: watch::Sender<LinkState>,
}

impl<F: Feed> Driver<F> {
    async fn run(mut self) {
        let mut attempt = 0;
        loop {
            let Some(params) = self.wait_ready().await else { return };
            if attempt == 0 {
                self.set_link(LinkState::Connecting);
            }
            self.wake.mark_unchanged();
            let end = match F::connect(&*self.source, &params).await {
                Ok(stream) => {
                    self.set_link(LinkState::Connected);
                    self.pump(stream, &params).await
                }
                Err(e) => End::Lost { error: e.to_string(), healthy: false },
            };
            match end {
                End::Shutdown => return,
                End::Done => attempt = 0,
                End::Lost { error, healthy } => {
                    attempt = if healthy { 1 } else { attempt + 1 };
                    tracing::debug!(stream = self.kind.as_str(), attempt, "stream disconnected: {error}");
                    self.feed.lost(&self.demand.borrow());
                    self.set_link(LinkState::Retrying { attempt, error });
                    if !self.backoff(attempt).await {
                        return;
                    }
                }
            }
        }
    }

    /// 等到内核在运行并且有订阅者，返回连接参数。等待期间清空数据。
    async fn wait_ready(&mut self) -> Option<F::Params> {
        let mut cleared = None;
        loop {
            let running = self.core.borrow_and_update().core.is_running();
            {
                let demand = self.demand.borrow_and_update();
                let why = match F::params(&demand) {
                    Some(params) if running => return Some(params),
                    Some(_) => Reset::CoreStopped,
                    None => Reset::Unsubscribed,
                };
                if cleared != Some(why) {
                    self.feed.reset(why, &demand);
                    cleared = Some(why);
                }
            }
            self.set_link(LinkState::Idle);
            tokio::select! {
                changed = self.core.changed() => changed.ok()?,
                changed = self.demand.changed() => changed.ok()?,
            }
        }
    }

    async fn pump(&mut self, mut stream: EventStream<F::Item>, params: &F::Params) -> End {
        let started = Instant::now();
        let mut received = false;
        // 订阅者全部释放的时间
        let mut idle_since = None;
        loop {
            let now = Instant::now();
            let grace = idle_since.map(|at| at + GRACE);
            let flush = self.feed.flush_at();
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(item)) => {
                        received = true;
                        self.feed.item(item, &self.demand.borrow(), Instant::now());
                    }
                    end => {
                        let error = match end {
                            Some(Err(e)) => e.to_string(),
                            _ => "closed by the core".to_owned(),
                        };
                        let healthy = received || started.elapsed() >= BACKOFF_MAX;
                        return End::Lost { error, healthy };
                    }
                },
                changed = self.core.changed() => {
                    if changed.is_err() {
                        return End::Shutdown;
                    }
                    if !self.core.borrow_and_update().core.is_running() {
                        return End::Done;
                    }
                }
                changed = self.demand.changed() => {
                    if changed.is_err() {
                        return End::Shutdown;
                    }
                    match F::params(&self.demand.borrow_and_update()) {
                        None => {
                            idle_since.get_or_insert(now);
                        }
                        Some(p) if p == *params => idle_since = None,
                        // 日志级别变了
                        Some(_) => return End::Done,
                    }
                }
                changed = self.wake.changed() => {
                    return if changed.is_ok() { End::Done } else { End::Shutdown };
                }
                () = tokio::time::sleep_until(grace.unwrap_or(now)), if grace.is_some() => return End::Done,
                () = tokio::time::sleep_until(flush.unwrap_or(now)), if flush.is_some() => {
                    self.feed.flush(&self.demand.borrow(), Instant::now());
                }
            }
        }
    }

    /// 等待重连。内核状态、订阅变化或者要求重连时提前结束。
    async fn backoff(&mut self, attempt: u32) -> bool {
        tokio::select! {
            () = tokio::time::sleep(backoff_delay(attempt)) => true,
            changed = self.core.changed() => changed.is_ok(),
            changed = self.demand.changed() => changed.is_ok(),
            changed = self.wake.changed() => changed.is_ok(),
        }
    }

    fn set_link(&self, state: LinkState) {
        self.link.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }
}

/// 0.5 秒起，每次加倍，最多 5 秒
fn backoff_delay(attempt: u32) -> Duration {
    BACKOFF_MIN.saturating_mul(1 << attempt.saturating_sub(1).min(16)).min(BACKOFF_MAX)
}

fn set_default<T: Default + PartialEq>(tx: &watch::Sender<T>) {
    tx.send_if_modified(|value| {
        let changed = *value != T::default();
        *value = T::default();
        changed
    });
}

struct TrafficFeed(watch::Sender<Traffic>);

impl Feed for TrafficFeed {
    type Demand = ();
    type Params = ();
    type Item = Traffic;

    fn params(_: &()) -> Option<()> {
        Some(())
    }

    fn connect(source: &dyn Source, _: &()) -> Connect<Traffic> {
        source.traffic()
    }

    fn item(&mut self, item: Traffic, _: &(), _: Instant) {
        // 每秒都通知，曲线按次数取样
        self.0.send_replace(item);
    }

    /// 速率不再准确；累计值保留到重连
    fn lost(&mut self, _: &()) {
        self.0.send_if_modified(|t| {
            let changed = t.up != 0 || t.down != 0;
            (t.up, t.down) = (0, 0);
            changed
        });
    }

    fn reset(&mut self, _: Reset, _: &()) {
        set_default(&self.0);
    }
}

struct MemoryFeed(watch::Sender<Memory>);

impl Feed for MemoryFeed {
    type Demand = usize;
    type Params = ();
    type Item = Memory;

    fn params(count: &usize) -> Option<()> {
        (*count > 0).then_some(())
    }

    fn connect(source: &dyn Source, _: &()) -> Connect<Memory> {
        source.memory()
    }

    fn item(&mut self, item: Memory, _: &usize, _: Instant) {
        self.0.send_replace(item);
    }

    fn reset(&mut self, _: Reset, _: &usize) {
        set_default(&self.0);
    }
}

#[cfg(test)]
mod tests;
