//! 定时任务（docs/05-profiles.md §5）：订阅自动更新，以及自动测速、定时备份等周期任务。
//!
//! 到期时间按墙上时钟计算，每次最多睡 5 分钟就重新检查，系统休眠或修改时间之后也不会错过。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cm_config::{AppSettings, ConfigStore, Effects, ProfileItem, ProfileKind, Uid};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use super::{ProfileService, UpdateOptions};
use crate::core::manager::RunState;
use crate::error::Result;
use crate::settings::EffectHandler;

/// 内核进入 Running 之后再等一会，让“内核代理”可用
const START_DELAY: Duration = Duration::from_secs(10);
/// 内核迟迟没有启动（找不到内核、启动失败）时不再等它
const START_FALLBACK: Duration = Duration::from_secs(60);
const MAX_CONCURRENT: usize = 2;
const RETRY_DELAYS: [Duration; 3] =
    [Duration::from_secs(60), Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];
const MAX_SLEEP: Duration = Duration::from_secs(5 * 60);

/// 由设置决定间隔的周期任务。启动或开启后先等 [`first_delay`](Self::first_delay)，之后每次执行完再等一个间隔。
pub trait PeriodicJob: Send + Sync {
    /// None 表示关闭
    fn interval(&self, settings: &AppSettings) -> Option<Duration>;
    /// 调度器启动、任务加入或者从关闭变为开启之后第一次执行前等待的时间，默认一个间隔
    fn first_delay(&self, interval: Duration) -> Duration {
        interval
    }
    fn run(&self) -> BoxFuture<'_, ()>;
}

pub struct SchedulerDeps {
    pub profiles: ProfileService,
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub core: watch::Receiver<Arc<RunState>>,
}

/// 调度器 actor 的句柄。所有句柄释放后 actor 退出，进行中的更新被取消。
#[derive(Clone)]
pub struct UpdateScheduler {
    tx: mpsc::UnboundedSender<Command>,
}

enum Command {
    Reschedule,
    AddJob(&'static str, Arc<dyn PeriodicJob>),
}

impl UpdateScheduler {
    pub fn spawn(rt: &Handle, deps: SchedulerDeps) -> Self {
        Self::spawn_with(rt, deps, START_DELAY)
    }

    fn spawn_with(rt: &Handle, deps: SchedulerDeps, start_delay: Duration) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        rt.spawn(Actor::new(deps).run(rx, start_delay));
        Self { tx }
    }

    /// 同名的任务会被替换
    pub fn add_job(&self, name: &'static str, job: Arc<dyn PeriodicJob>) {
        let _ = self.tx.send(Command::AddJob(name, job));
    }

    /// 重新读取周期任务的间隔。订阅的变化调度器自己会发现。
    pub fn reschedule(&self) {
        let _ = self.tx.send(Command::Reschedule);
    }
}

impl EffectHandler for UpdateScheduler {
    fn run(&self, _effect: Effects) -> BoxFuture<'_, Result<()>> {
        self.reschedule();
        Box::pin(std::future::ready(Ok(())))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Profile(Uid),
    Job(&'static str),
}

/// 自动更新连续失败的记录
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Failure {
    /// unix 秒
    at: u64,
    attempts: usize,
}

impl Failure {
    /// 前几次按退避重试，之后回到正常周期；正常周期也失败时重新开始退避
    fn next(previous: Option<Failure>, at: u64) -> Self {
        let attempts = match previous {
            Some(f) if f.attempts <= RETRY_DELAYS.len() => f.attempts + 1,
            _ => 1,
        };
        Self { at, attempts }
    }

    fn delay(&self, interval: Duration) -> Duration {
        RETRY_DELAYS.get(self.attempts - 1).copied().unwrap_or(interval)
    }
}

enum Event {
    Command(Option<Command>),
    Profiles(bool),
    Finished(Key, bool),
    Tick,
}

struct Actor {
    deps: SchedulerDeps,
    /// 任务和当前生效的间隔
    jobs: HashMap<&'static str, (Arc<dyn PeriodicJob>, Option<Duration>)>,
    due: HashMap<Key, SystemTime>,
    /// 已经到期、等待空位的订阅
    waiting: VecDeque<Uid>,
    running: HashSet<Key>,
    failures: HashMap<Uid, Failure>,
    tasks: FuturesUnordered<BoxFuture<'static, (Key, bool)>>,
}

impl Actor {
    fn new(deps: SchedulerDeps) -> Self {
        Self {
            deps,
            jobs: HashMap::new(),
            due: HashMap::new(),
            waiting: VecDeque::new(),
            running: HashSet::new(),
            failures: HashMap::new(),
            tasks: FuturesUnordered::new(),
        }
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Command>, start_delay: Duration) {
        let start = wait_for_core(self.deps.core.clone(), start_delay);
        tokio::pin!(start);
        loop {
            tokio::select! {
                () = &mut start => break,
                command = rx.recv() => match command {
                    Some(Command::AddJob(name, job)) => {
                        self.jobs.insert(name, (job, None));
                    }
                    Some(Command::Reschedule) => {}
                    None => return,
                },
            }
        }
        tracing::debug!("update scheduler started");
        let mut profiles = self.deps.profiles.subscribe();
        profiles.mark_unchanged();
        self.reschedule_jobs();
        self.reschedule_profiles();
        self.fire_due();

        loop {
            let sleep = self.next_wake();
            let event = tokio::select! {
                command = rx.recv() => Event::Command(command),
                changed = profiles.changed() => Event::Profiles(changed.is_ok()),
                Some((key, ok)) = self.tasks.next(), if !self.tasks.is_empty() => Event::Finished(key, ok),
                () = tokio::time::sleep(sleep) => Event::Tick,
            };
            match event {
                Event::Command(None) | Event::Profiles(false) => return,
                Event::Command(Some(Command::AddJob(name, job))) => {
                    self.jobs.insert(name, (job, None));
                    self.due.remove(&Key::Job(name));
                    self.reschedule_jobs();
                }
                Event::Command(Some(Command::Reschedule)) => self.reschedule_jobs(),
                Event::Profiles(true) => self.reschedule_profiles(),
                Event::Finished(key, ok) => self.finished(key, ok),
                Event::Tick => {}
            }
            self.fire_due();
        }
    }

    fn next_wake(&self) -> Duration {
        let now = SystemTime::now();
        self.due.values().min().map_or(MAX_SLEEP, |at| at.duration_since(now).unwrap_or_default().min(MAX_SLEEP))
    }

    fn reschedule_jobs(&mut self) {
        let settings = self.deps.settings.get();
        let now = SystemTime::now();
        for (name, (job, current)) in &mut self.jobs {
            let interval = job.interval(&settings).filter(|i| !i.is_zero());
            if interval == *current {
                continue;
            }
            let delay = match (*current, interval) {
                (None, Some(interval)) => job.first_delay(interval),
                (_, interval) => interval.unwrap_or_default(),
            };
            *current = interval;
            let key = Key::Job(name);
            match interval {
                // 正在执行的任务结束后按新间隔安排
                Some(_) if !self.running.contains(&key) => {
                    self.due.insert(key, now + delay);
                }
                _ => {
                    self.due.remove(&key);
                }
            }
        }
    }

    /// 按订阅列表重新计算到期时间。正在更新和等待更新的不动。
    fn reschedule_profiles(&mut self) {
        let profiles = self.deps.profiles.get();
        let mut eligible = HashSet::new();
        for item in &profiles.items {
            let Some(interval) = auto_interval(item) else { continue };
            eligible.insert(item.uid.clone());
            // 手动更新成功了
            if self.failures.get(&item.uid).is_some_and(|f| item.updated.unwrap_or(0) >= f.at) {
                self.failures.remove(&item.uid);
            }
            let key = Key::Profile(item.uid.clone());
            if self.running.contains(&key) || self.waiting.contains(&item.uid) {
                continue;
            }
            let due = profile_due(item.updated, interval, self.failures.get(&item.uid));
            self.due.insert(key, due);
        }
        self.due.retain(|key, _| !matches!(key, Key::Profile(uid) if !eligible.contains(uid)));
        self.waiting.retain(|uid| eligible.contains(uid));
        self.failures.retain(|uid, _| eligible.contains(uid));
    }

    fn fire_due(&mut self) {
        let now = SystemTime::now();
        let mut due: Vec<(SystemTime, Key)> =
            self.due.iter().filter(|(_, at)| **at <= now).map(|(key, at)| (*at, key.clone())).collect();
        // 先到期的先更新
        due.sort_by_key(|(at, _)| *at);
        for (_, key) in due {
            self.due.remove(&key);
            match key {
                Key::Profile(uid) => self.waiting.push_back(uid),
                Key::Job(name) => self.start_job(name),
            }
        }
        self.start_waiting();
    }

    fn start_job(&mut self, name: &'static str) {
        let Some((job, _)) = self.jobs.get(name) else { return };
        let job = job.clone();
        self.running.insert(Key::Job(name));
        tracing::debug!(job = name, "running periodic job");
        self.tasks.push(Box::pin(async move {
            job.run().await;
            (Key::Job(name), true)
        }));
    }

    fn start_waiting(&mut self) {
        while self.running.iter().filter(|key| matches!(key, Key::Profile(_))).count() < MAX_CONCURRENT {
            let Some(uid) = self.waiting.pop_front() else { return };
            tracing::info!(%uid, "auto-updating profile");
            let task = self.deps.profiles.update(uid.clone(), UpdateOptions { scheduled: true, ..Default::default() });
            let key = Key::Profile(uid);
            self.running.insert(key.clone());
            self.tasks.push(Box::pin(async move {
                let ok = match task.await {
                    Ok(_) => true,
                    Err(e) => {
                        tracing::warn!("auto-update failed: {e}");
                        false
                    }
                };
                (key, ok)
            }));
        }
    }

    fn finished(&mut self, key: Key, ok: bool) {
        self.running.remove(&key);
        match key {
            Key::Profile(uid) => {
                if ok {
                    self.failures.remove(&uid);
                } else {
                    let failure = Failure::next(self.failures.get(&uid).copied(), unix_now());
                    self.failures.insert(uid, failure);
                }
                self.reschedule_profiles();
            }
            Key::Job(name) => {
                if let Some((_, Some(interval))) = self.jobs.get(name) {
                    self.due.insert(key, SystemTime::now() + *interval);
                }
            }
        }
    }
}

async fn wait_for_core(mut core: watch::Receiver<Arc<RunState>>, delay: Duration) {
    let running = core.wait_for(|s| s.core.is_running());
    if tokio::time::timeout(START_FALLBACK, running).await.is_err() {
        tracing::info!("the core is not running, starting the update scheduler anyway");
    }
    tokio::time::sleep(delay).await;
}

/// 参与自动更新的订阅的更新间隔
fn auto_interval(item: &ProfileItem) -> Option<Duration> {
    let minutes = item.option.update_interval.filter(|m| *m > 0)?;
    let eligible = item.kind == ProfileKind::Remote && item.url.is_some() && item.option.allow_auto_update();
    eligible.then(|| Duration::from_secs(minutes.saturating_mul(60)))
}

fn profile_due(updated: Option<u64>, interval: Duration, failure: Option<&Failure>) -> SystemTime {
    let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    match failure {
        Some(f) => at(f.at) + f.delay(interval),
        None => at(updated.unwrap_or(0)) + interval,
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cm_config::ProfileOption;

    use super::*;
    use crate::profiles::download::tests::{response, serve};
    use crate::profiles::tests::service;
    use crate::profiles::{ImportOptions, MetaPatch};
    use crate::runtime::service::tests::setup;

    #[test]
    fn backoff_then_normal_cycle() {
        let interval = Duration::from_secs(3600);
        let mut failure = None;
        let mut delays = Vec::new();
        for at in 0..5 {
            let next = Failure::next(failure, at);
            delays.push(next.delay(interval).as_secs());
            failure = Some(next);
        }
        assert_eq!(delays, [60, 300, 900, 3600, 60]);

        let f = Failure { at: 1000, attempts: 2 };
        let due = profile_due(Some(10), interval, Some(&f));
        assert_eq!(due, SystemTime::UNIX_EPOCH + Duration::from_secs(1300));
        assert_eq!(profile_due(Some(10), interval, None), SystemTime::UNIX_EPOCH + Duration::from_secs(3610));
    }

    #[test]
    fn only_remote_profiles_with_auto_update() {
        let mut item = ProfileItem::new(ProfileKind::Remote, "r");
        item.option.update_interval = Some(30);
        assert_eq!(auto_interval(&item), None);
        item.url = Some("https://example.com".into());
        assert_eq!(auto_interval(&item), Some(Duration::from_secs(1800)));
        item.option.allow_auto_update = Some(false);
        assert_eq!(auto_interval(&item), None);
        item.option.allow_auto_update = None;
        item.option.update_interval = Some(0);
        assert_eq!(auto_interval(&item), None);
        let mut local = ProfileItem::new(ProfileKind::Local, "l");
        local.option.update_interval = Some(30);
        assert_eq!(auto_interval(&local), None);
    }

    #[derive(Default)]
    struct Counter {
        runs: AtomicUsize,
        disabled: AtomicBool,
    }

    impl PeriodicJob for Counter {
        fn interval(&self, _: &AppSettings) -> Option<Duration> {
            (!self.disabled.load(Ordering::SeqCst)).then_some(Duration::from_millis(20))
        }

        fn run(&self) -> BoxFuture<'_, ()> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    /// 间隔很长，第一次立即执行
    #[derive(Default)]
    struct Soon(AtomicUsize);

    impl PeriodicJob for Soon {
        fn interval(&self, _: &AppSettings) -> Option<Duration> {
            Some(Duration::from_secs(3600))
        }

        fn first_delay(&self, _: Duration) -> Duration {
            Duration::ZERO
        }

        fn run(&self) -> BoxFuture<'_, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    async fn eventually(mut done: impl FnMut() -> bool) {
        let wait = async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("timed out");
    }

    #[tokio::test]
    async fn updates_due_profiles_and_runs_jobs() {
        let f = setup();
        let profiles = service(&f);
        let (addr, seen) = serve(|head| {
            if head.starts_with("GET /bad") {
                response("503 Service Unavailable", &[], b"")
            } else {
                response("200 OK", &[], b"proxies: []\n")
            }
        })
        .await;
        let import = |path: &str, option: ProfileOption| {
            profiles.import_url(format!("http://{addr}/{path}"), ImportOptions { option, ..Default::default() })
        };
        let good = import("good", ProfileOption::default()).await.unwrap().uid;
        let bad = import("later", ProfileOption::default()).await.unwrap().uid;
        let off =
            import("off", ProfileOption { allow_auto_update: Some(false), ..Default::default() }).await.unwrap().uid;
        let patch = MetaPatch { url: Some(format!("http://{addr}/bad")), ..Default::default() };
        profiles.patch_meta(bad.clone(), patch).await.unwrap();
        // 都已经过期
        f.profiles
            .update(|p| {
                for item in p.items.iter_mut().filter(|i| i.kind == ProfileKind::Remote) {
                    item.updated = Some(0);
                }
            })
            .await
            .unwrap();
        seen.lock().clear();

        // 内核状态的发送端已关闭：不等内核，直接开始
        let (tx, core) = watch::channel(f.core.state());
        drop(tx);
        let deps = SchedulerDeps { profiles: profiles.clone(), settings: f.settings.clone(), core };
        let scheduler = UpdateScheduler::spawn_with(&Handle::current(), deps, Duration::ZERO);
        let counter = Arc::new(Counter::default());
        scheduler.add_job("counter", counter.clone());
        let soon = Arc::new(Soon::default());
        scheduler.add_job("soon", soon.clone());

        let status = profiles.status();
        eventually(|| {
            let updated = profiles.get().find(&good).unwrap().updated.unwrap_or(0) > 0;
            updated && status.borrow().get(&bad).is_some_and(|s| s.last_error.is_some())
        })
        .await;
        eventually(|| counter.runs.load(Ordering::SeqCst) >= 2).await;
        eventually(|| soon.0.load(Ordering::SeqCst) == 1).await;

        // 成功的等下一个周期，失败的一分钟后重试，关闭自动更新的不动
        tokio::time::sleep(Duration::from_millis(200)).await;
        let paths: Vec<String> =
            seen.lock().iter().map(|head| head.split(' ').nth(1).unwrap_or_default().to_owned()).collect();
        assert_eq!(paths.iter().filter(|p| *p == "/good").count(), 1, "{paths:?}");
        assert!(paths.iter().all(|p| p == "/good" || p == "/bad"), "{paths:?}");
        assert_eq!(profiles.get().find(&off).unwrap().updated, Some(0));

        // 关闭任务
        counter.disabled.store(true, Ordering::SeqCst);
        scheduler.reschedule();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runs = counter.runs.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(counter.runs.load(Ordering::SeqCst), runs);
        // 第一次之后按间隔
        assert_eq!(soon.0.load(Ordering::SeqCst), 1);
    }
}
