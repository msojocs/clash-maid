//! 延迟测试的结果（docs/02-core.md §8.4）。按 `(测试 URL, 名字)` 记录，30 分钟后过期。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cg_config::settings::LatencySettings;
use cg_mihomo::{Delay, DelayHistory, DelayTest, Proxy};
use jiff::Timestamp;
use tokio::sync::watch;

pub const DEFAULT_TEST_URL: &str = "https://cp.cloudflare.com/generate_204";
pub const DELAY_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DelayState {
    Testing,
    Ms(u32),
    Timeout,
    Failed(String),
}

impl From<Delay> for DelayState {
    fn from(delay: Delay) -> Self {
        match delay {
            Delay::Ms(ms) => Self::Ms(ms),
            Delay::Timeout => Self::Timeout,
            Delay::Failed(message) => Self::Failed(message),
        }
    }
}

impl DelayState {
    /// mihomo 的历史记录里 0 表示失败，不区分超时和其他错误
    fn from_history(h: &DelayHistory) -> Self {
        if h.delay == 0 { Self::Timeout } else { Self::Ms(h.delay) }
    }
}

#[derive(Clone, Debug)]
struct Record {
    state: DelayState,
    at: Timestamp,
}

#[derive(Clone, Debug, Default)]
pub struct DelayMap {
    /// 测试 URL → 名字 → 结果
    by_url: HashMap<String, HashMap<String, Record>>,
}

impl DelayMap {
    /// 显示用的延迟：本地的测试结果和 mihomo 记录的历史（包括组的自动健康检查）中较新的一个
    pub fn get(&self, proxy: &Proxy, url: &str) -> Option<DelayState> {
        self.get_at(proxy, url, Timestamp::now())
    }

    pub(super) fn get_at(&self, proxy: &Proxy, url: &str, now: Timestamp) -> Option<DelayState> {
        let local = self.by_url.get(url).and_then(|m| m.get(&proxy.name)).filter(|r| !expired(r, now));
        if let Some(r) = local
            && r.state == DelayState::Testing
        {
            return Some(DelayState::Testing);
        }
        let history = proxy.extra.get(url).map(|s| &s.history).unwrap_or(&proxy.history).last();
        match (local, history) {
            (Some(r), Some(h)) if h.time > r.at => Some(DelayState::from_history(h)),
            (Some(r), _) => Some(r.state.clone()),
            (None, Some(h)) => Some(DelayState::from_history(h)),
            (None, None) => None,
        }
    }

    pub fn is_testing(&self, name: &str, url: &str) -> bool {
        self.by_url.get(url).and_then(|m| m.get(name)).is_some_and(|r| r.state == DelayState::Testing)
    }

    fn set(&mut self, url: &str, name: &str, state: DelayState, at: Timestamp) {
        let names = self.by_url.entry(url.to_owned()).or_default();
        names.insert(name.to_owned(), Record { state, at });
    }

    fn retain(&mut self, mut keep: impl FnMut(&Record) -> bool) {
        self.by_url.retain(|_, names| {
            names.retain(|_, r| keep(r));
            !names.is_empty()
        });
    }
}

/// 测试中的记录不过期，由发起测试的一方负责清理
fn expired(r: &Record, now: Timestamp) -> bool {
    r.state != DelayState::Testing && Duration::try_from(now.duration_since(r.at)).is_ok_and(|age| age >= DELAY_TTL)
}

/// 测试结果的发布者。可以 clone，共享同一份结果。
#[derive(Clone, Default)]
pub struct DelayStore {
    tx: Arc<watch::Sender<DelayMap>>,
}

impl DelayStore {
    pub fn subscribe(&self) -> watch::Receiver<DelayMap> {
        self.tx.subscribe()
    }

    /// 系统唤醒后调用：之前的结果不再可信，回退到 mihomo 的记录或者显示未测
    pub fn expire_all(&self) {
        self.tx.send_if_modified(|map| {
            let before = map.by_url.values().map(HashMap::len).sum::<usize>();
            map.retain(|r| r.state == DelayState::Testing);
            before != map.by_url.values().map(HashMap::len).sum::<usize>()
        });
    }

    pub(super) fn begin<'a>(&self, url: &str, names: impl IntoIterator<Item = &'a str>) -> TestBatch {
        let now = Timestamp::now();
        let names: Vec<String> = names.into_iter().map(str::to_owned).collect();
        self.tx.send_modify(|map| {
            map.retain(|r| !expired(r, now));
            for name in &names {
                map.set(url, name, DelayState::Testing, now);
            }
        });
        TestBatch { store: self.clone(), url: url.to_owned(), names }
    }

    pub fn snapshot(&self) -> DelayMap {
        self.tx.borrow().clone()
    }
}

/// 一批测试的守卫：drop 时清掉还在“测试中”的记录（测试被取消）
pub(super) struct TestBatch {
    store: DelayStore,
    url: String,
    names: Vec<String>,
}

impl TestBatch {
    pub(super) fn finish(&self, name: &str, state: DelayState) {
        self.finish_all([(name, state)]);
    }

    pub(super) fn finish_all<'a>(&self, results: impl IntoIterator<Item = (&'a str, DelayState)>) {
        let now = Timestamp::now();
        self.store.tx.send_modify(|map| {
            for (name, state) in results {
                map.set(&self.url, name, state, now);
            }
        });
    }
}

impl Drop for TestBatch {
    fn drop(&mut self) {
        self.store.tx.send_if_modified(|map| {
            let Some(names) = map.by_url.get_mut(&self.url) else { return false };
            let before = names.len();
            for name in &self.names {
                if names.get(name).is_some_and(|r| r.state == DelayState::Testing) {
                    names.remove(name);
                }
            }
            before != names.len()
        });
    }
}

/// 测试 URL 的优先级：临时输入 > 组的 testUrl > 设置 > 内置默认值
pub fn test_url(custom: Option<&str>, group: Option<&Proxy>, settings: &LatencySettings) -> String {
    let nonempty = |s: &str| !s.trim().is_empty();
    custom
        .filter(|s| nonempty(s))
        .or_else(|| group.and_then(|g| g.test_url.as_deref()).filter(|s| nonempty(s)))
        .or(Some(settings.test_url.as_str()).filter(|s| nonempty(s)))
        .unwrap_or(DEFAULT_TEST_URL)
        .trim()
        .to_owned()
}

pub(super) fn delay_test(url: String, settings: &LatencySettings) -> DelayTest {
    DelayTest::new(url, Duration::from_millis(u64::from(settings.timeout_ms.max(1))))
}
