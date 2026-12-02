use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::SystemTime;

use cg_config::settings::CoreChannel;
use cg_mihomo::{Connection, Endpoint, MihomoError};
use chrono::{DateTime, Utc};
use futures::channel::mpsc as chan;
use parking_lot::Mutex;

use super::logs::{BATCH_INTERVAL, BATCH_SIZE, CHANNEL_CAPACITY, MAX_BACKLOG};
use super::*;
use crate::core::manager::{CoreState, RunMode, ServiceHealth};

/// 假的 WebSocket：每次连接给出一个由测试控制的流
struct Pipe<T> {
    senders: Mutex<Vec<chan::UnboundedSender<cg_mihomo::Result<T>>>>,
    connects: Mutex<Vec<Instant>>,
    refuse: AtomicBool,
}

impl<T> Default for Pipe<T> {
    fn default() -> Self {
        Self { senders: Mutex::default(), connects: Mutex::default(), refuse: AtomicBool::new(false) }
    }
}

impl<T: Send + 'static> Pipe<T> {
    fn open(&self) -> Connect<T> {
        self.connects.lock().push(Instant::now());
        let result = if self.refuse.load(Ordering::SeqCst) {
            Err(MihomoError::Io(io::ErrorKind::ConnectionRefused.into()))
        } else {
            let (tx, rx) = chan::unbounded();
            self.senders.lock().push(tx);
            Ok(rx.boxed())
        };
        Box::pin(std::future::ready(result))
    }

    fn send(&self, item: T) {
        self.senders.lock().last().unwrap().unbounded_send(Ok(item)).unwrap();
    }

    /// 内核那边断开
    fn cut(&self) {
        self.senders.lock().clear();
    }

    fn connects(&self) -> usize {
        self.connects.lock().len()
    }

    /// 驱动任务还没有断开的连接数
    fn open_count(&self) -> usize {
        self.senders.lock().iter().filter(|tx| !tx.is_closed()).count()
    }
}

#[derive(Default)]
struct Fake {
    traffic: Pipe<Traffic>,
    memory: Pipe<Memory>,
    connections: Pipe<ConnectionsSnapshot>,
    logs: Pipe<LogMessage>,
    levels: Mutex<Vec<LogLevel>>,
    intervals: AtomicUsize,
}

impl Source for Fake {
    fn traffic(&self) -> Connect<Traffic> {
        self.traffic.open()
    }

    fn memory(&self) -> Connect<Memory> {
        self.memory.open()
    }

    fn connections(&self, interval: Duration) -> Connect<ConnectionsSnapshot> {
        self.intervals.store(interval.as_millis() as usize, Ordering::SeqCst);
        self.connections.open()
    }

    fn logs(&self, level: LogLevel) -> Connect<LogMessage> {
        self.levels.lock().push(level);
        self.logs.open()
    }
}

fn state(core: CoreState) -> Arc<RunState> {
    Arc::new(RunState {
        core,
        service: ServiceHealth::Unknown,
        service_version: None,
        is_elevated: false,
        tun_capable: false,
        controller: Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
        core_version: None,
        core_path: None,
        channel: CoreChannel::Stable,
    })
}

fn running() -> Arc<RunState> {
    state(CoreState::Running { mode: RunMode::Sidecar, pid: None, version: "test".into(), since: SystemTime::now() })
}

fn setup() -> (Arc<Fake>, watch::Sender<Arc<RunState>>, StreamHub) {
    let fake = Arc::new(Fake::default());
    let (core, rx) = watch::channel(state(CoreState::Stopped));
    let hub = StreamHub::new(&Handle::current(), fake.clone(), rx);
    (fake, core, hub)
}

/// 时间是暂停的：先让所有任务跑到空闲，再前进一点
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

#[tokio::test(start_paused = true)]
async fn traffic_follows_core_state() {
    let (fake, core, hub) = setup();
    let mut traffic = hub.traffic();
    let link = hub.link(StreamKind::Traffic);
    settle().await;
    assert_eq!(fake.traffic.connects(), 0);
    assert_eq!(*link.borrow(), LinkState::Idle);

    core.send_replace(running());
    settle().await;
    assert_eq!(*link.borrow(), LinkState::Connected);
    fake.traffic.send(Traffic { up: 1, down: 2, up_total: 10, down_total: 20 });
    traffic.changed().await.unwrap();
    assert_eq!(traffic.borrow_and_update().up_total, 10);

    // 断线：速率归零，累计值保留；连不上时退避 0.5 秒到 5 秒
    fake.traffic.refuse.store(true, Ordering::SeqCst);
    let cut_at = Instant::now();
    fake.traffic.cut();
    settle().await;
    assert_eq!(*traffic.borrow(), Traffic { up: 0, down: 0, up_total: 10, down_total: 20 });
    assert!(matches!(&*link.borrow(), LinkState::Retrying { attempt: 1, .. }), "{:?}", link.borrow());
    tokio::time::sleep(Duration::from_secs(25)).await;
    let mut times = vec![cut_at];
    times.extend_from_slice(&fake.traffic.connects.lock()[1..]);
    // 以 0.1 秒为单位
    let gaps: Vec<u128> = times.windows(2).map(|w| ((w[1] - w[0]).as_millis() + 50) / 100).collect();
    assert_eq!(gaps[..6], [5, 10, 20, 40, 50, 50]);
    assert!(matches!(&*link.borrow(), LinkState::Retrying { attempt, .. } if *attempt >= 7));

    // 连上之后计数归零
    fake.traffic.refuse.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(*link.borrow(), LinkState::Connected);
    fake.traffic.send(Traffic { up: 5, down: 5, up_total: 11, down_total: 21 });
    settle().await;
    let before = fake.traffic.connects();
    fake.traffic.cut();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(fake.traffic.connects(), before + 1);

    // 内核停止：断开并清零
    core.send_replace(state(CoreState::Stopped));
    settle().await;
    assert_eq!(fake.traffic.open_count(), 0);
    assert_eq!(*traffic.borrow_and_update(), Traffic::default());
    assert_eq!(*link.borrow(), LinkState::Idle);

    // hub 释放后驱动任务退出
    core.send_replace(running());
    settle().await;
    assert_eq!(fake.traffic.open_count(), 1);
    drop(hub);
    settle().await;
    assert_eq!(fake.traffic.open_count(), 0);
    assert!(traffic.has_changed().is_err());
}

#[tokio::test(start_paused = true)]
async fn subscriptions_are_ref_counted() {
    let (fake, core, hub) = setup();
    core.send_replace(running());
    settle().await;
    assert_eq!(fake.memory.connects(), 0);

    let a = hub.memory();
    let b = hub.memory();
    settle().await;
    assert_eq!((fake.memory.connects(), fake.memory.open_count()), (1, 1));
    fake.memory.send(Memory { inuse: 5, oslimit: 0 });
    settle().await;
    assert_eq!(a.borrow().inuse, 5);
    let probe = (*a).clone();

    // 全部释放后还有 5 秒宽限期，期间重新订阅不会重连
    drop(a);
    drop(b);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(fake.memory.open_count(), 1);
    let c = hub.memory();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((fake.memory.connects(), fake.memory.open_count()), (1, 1));

    // 要求重连：只影响连着的流
    hub.reconnect();
    settle().await;
    assert_eq!((fake.memory.connects(), fake.memory.open_count()), (2, 1));
    assert_eq!((fake.traffic.connects(), fake.connections.connects()), (2, 0));

    drop(c);
    tokio::time::sleep(GRACE + Duration::from_millis(10)).await;
    assert_eq!(fake.memory.open_count(), 0);
    assert_eq!(*probe.borrow(), Memory::default());
    assert_eq!(*hub.link(StreamKind::Memory).borrow(), LinkState::Idle);
}

fn conn(id: &str, start: i64, upload: u64, download: u64) -> Connection {
    Connection {
        id: id.into(),
        metadata: Default::default(),
        upload,
        download,
        start: DateTime::from_timestamp(start, 0).unwrap(),
        chains: Vec::new(),
        provider_chains: Vec::new(),
        rule: String::new(),
        rule_payload: String::new(),
    }
}

fn snapshot(connections: Vec<Connection>) -> ConnectionsSnapshot {
    ConnectionsSnapshot { download_total: 100, upload_total: 50, connections, memory: 7 }
}

fn ids(entries: &[Arc<ConnectionEntry>]) -> Vec<&str> {
    entries.iter().map(|e| e.connection.id.as_str()).collect()
}

#[test]
fn tracker_computes_speeds_and_keeps_closed() {
    let t0 = Instant::now();
    let w0 = Utc::now();
    let mut tracker = ConnectionsTracker::default();

    // 第一份快照没有参照
    let view = tracker.update(snapshot(vec![conn("a", 1, 100, 1000), conn("b", 2, 0, 0)]), t0, w0);
    assert_eq!(ids(&view.active), ["b", "a"]);
    assert!(view.active.iter().all(|e| e.upload_speed == 0 && e.download_speed == 0));
    assert_eq!((view.upload_total, view.download_total, view.memory), (50, 100, 7));

    let t1 = t0 + Duration::from_secs(2);
    let w1 = w0 + chrono::Duration::seconds(2);
    let view = tracker.update(snapshot(vec![conn("a", 1, 300, 1500), conn("c", 3, 50, 0)]), t1, w1);
    assert_eq!(ids(&view.active), ["c", "a"]);
    let speeds: Vec<_> = view.active.iter().map(|e| (e.upload_speed, e.download_speed)).collect();
    assert_eq!(speeds, [(25, 0), (100, 250)]);
    assert_eq!((view.upload_speed, view.download_speed), (125, 250));
    assert_eq!(ids(&view.closed), ["b"]);
    assert_eq!(view.closed[0].closed_at, Some(w1));

    // 内核停止：活动连接都算关闭，同时关闭的按开始时间从新到旧
    let view = tracker.close_all(w1);
    assert!(view.active.is_empty() && !tracker.is_live());
    assert_eq!(ids(&view.closed), ["c", "a", "b"]);
    assert!(view.closed.iter().all(|e| e.upload_speed == 0 && e.closed_at.is_some()));

    let mut now = t1;
    for i in 0..MAX_CLOSED + 10 {
        now += Duration::from_secs(1);
        tracker.update(snapshot(vec![conn(&format!("x{i}"), i as i64, 0, 0)]), now, w1);
    }
    let view = tracker.update(snapshot(Vec::new()), now, w1);
    assert_eq!(view.closed.len(), MAX_CLOSED);
    assert_eq!(view.closed[0].connection.id, format!("x{}", MAX_CLOSED + 9));
}

#[tokio::test(start_paused = true)]
async fn connections_view_is_published() {
    let (fake, core, hub) = setup();
    core.send_replace(running());
    let mut view = hub.connections();
    settle().await;
    assert_eq!(fake.intervals.load(Ordering::SeqCst), 1000);
    fake.connections.send(snapshot(vec![conn("a", 1, 0, 0)]));
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.connections.send(snapshot(vec![conn("a", 1, 2000, 0)]));
    settle().await;
    let current = view.borrow_and_update().clone();
    assert_eq!(ids(&current.active), ["a"]);
    // 两份快照之间隔了 1001 毫秒
    assert!((1990..=2000).contains(&current.active[0].upload_speed), "{}", current.active[0].upload_speed);

    // 内核停止：活动连接进入已关闭列表；没有订阅者之后清空
    core.send_replace(state(CoreState::Stopped));
    settle().await;
    let current = view.borrow_and_update().clone();
    assert!(current.active.is_empty());
    assert_eq!(ids(&current.closed), ["a"]);
    let probe = (*view).clone();
    drop(view);
    settle().await;
    assert!(probe.borrow().closed.is_empty());
}

fn log(level: LogLevel, payload: impl Into<String>) -> LogMessage {
    LogMessage { level, payload: payload.into() }
}

fn payloads(batch: &LogBatch) -> Vec<&str> {
    batch.entries.iter().map(|e| e.payload.as_str()).collect()
}

#[tokio::test(start_paused = true)]
async fn logs_are_batched_filtered_and_bounded() {
    let (fake, core, hub) = setup();
    core.send_replace(running());
    let mut info = hub.logs(LogLevel::Info);
    let mut warning = hub.logs(LogLevel::Warning);
    settle().await;
    assert_eq!(*fake.levels.lock(), [LogLevel::Info]);

    // 每 100 毫秒一批，各订阅按自己的级别过滤
    fake.logs.send(log(LogLevel::Info, "a"));
    fake.logs.send(log(LogLevel::Warning, "b"));
    settle().await;
    assert!(info.try_recv().is_err());
    tokio::time::sleep(BATCH_INTERVAL).await;
    assert_eq!(payloads(&info.try_recv().unwrap()), ["a", "b"]);
    assert_eq!(payloads(&warning.try_recv().unwrap()), ["b"]);

    // 更详细的级别需要重连；级别更高的订阅不影响连接
    let debug = hub.logs(LogLevel::Debug);
    settle().await;
    drop(debug);
    settle().await;
    drop(warning);
    let silent = hub.logs(LogLevel::Silent);
    settle().await;
    assert_eq!(*fake.levels.lock(), [LogLevel::Info, LogLevel::Debug, LogLevel::Info]);
    drop(silent);

    // 满一批立即发送
    for i in 0..BATCH_SIZE {
        fake.logs.send(log(LogLevel::Info, i.to_string()));
    }
    settle().await;
    assert_eq!(info.try_recv().unwrap().entries.len(), BATCH_SIZE);

    // 接收方处理不过来：先积压，积压满了丢弃最旧的
    let total = CHANNEL_CAPACITY * BATCH_SIZE + MAX_BACKLOG + 300;
    for i in 0..total {
        fake.logs.send(log(LogLevel::Info, i.to_string()));
    }
    settle().await;
    for _ in 0..CHANNEL_CAPACITY {
        let batch = info.try_recv().unwrap();
        assert_eq!((batch.entries.len(), batch.dropped), (BATCH_SIZE, 0));
    }
    assert!(info.try_recv().is_err());
    tokio::time::sleep(BATCH_INTERVAL).await;
    let batch = info.try_recv().unwrap();
    assert_eq!((batch.entries.len(), batch.dropped), (MAX_BACKLOG, 300));
    let first = CHANNEL_CAPACITY * BATCH_SIZE + 300;
    assert_eq!(batch.entries[0].payload, first.to_string());
    assert_eq!(batch.entries.last().unwrap().payload, (total - 1).to_string());

    // 内核停止时不等凑满一批
    fake.logs.send(log(LogLevel::Error, "last"));
    settle().await;
    core.send_replace(state(CoreState::Stopped));
    settle().await;
    assert_eq!(payloads(&info.try_recv().unwrap()), ["last"]);
    assert_eq!(fake.logs.open_count(), 0);
}
