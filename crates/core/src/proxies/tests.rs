use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use cm_config::settings::CoreChannel;
use cm_mihomo::{Connection, Endpoint, TunnelMode};
use jiff::{SignedDuration, Timestamp};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::*;
use crate::core::manager::{RunMode, ServiceHealth};

const FAST_URL: &str = "http://fast.test/204";
/// 假内核每次测速的耗时
const TEST_TIME: Duration = Duration::from_millis(100);

fn from_json<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// 组的顺序故意不按名字排列；Stray 不在 GLOBAL.all 中；Remote 1 只出现在 provider 中
fn sample_proxies() -> HashMap<String, Proxy> {
    [
        json!({"name": "DIRECT", "type": "Direct"}),
        json!({"name": "REJECT", "type": "Reject"}),
        json!({"name": "Tokyo", "type": "Vmess"}),
        json!({"name": "Osaka", "type": "Trojan"}),
        json!({"name": "Remote 2", "type": "Hysteria2"}),
        json!({"name": "Main", "type": "Selector", "now": "Fast",
               "all": ["Fast", "Tokyo", "Osaka", "Remote 1", "Remote 2", "DIRECT", "Gone"]}),
        json!({"name": "Fast", "type": "URLTest", "now": "Tokyo", "all": ["Tokyo", "Osaka"], "testUrl": FAST_URL}),
        json!({"name": "Backup", "type": "Fallback", "now": "Osaka", "all": ["Osaka", "Tokyo"]}),
        json!({"name": "Secret", "type": "Selector", "now": "DIRECT", "hidden": true, "all": ["DIRECT"]}),
        json!({"name": "Stray", "type": "Selector", "now": "REJECT", "all": ["REJECT"]}),
        json!({"name": "GLOBAL", "type": "Selector", "now": "DIRECT",
               "all": ["DIRECT", "REJECT", "Tokyo", "Osaka", "Main", "Fast", "Backup", "Secret"]}),
    ]
    .into_iter()
    .map(|v| {
        let p: Proxy = from_json(v);
        (p.name.clone(), p)
    })
    .collect()
}

fn sample_providers() -> HashMap<String, ProxyProvider> {
    [
        json!({"name": "remote", "vehicleType": "HTTP",
               "proxies": [{"name": "Remote 1", "type": "Hysteria2"}, {"name": "Remote 2", "type": "Hysteria2"}]}),
        json!({"name": "default", "vehicleType": "Compatible", "proxies": [{"name": "Tokyo", "type": "Vmess"}]}),
    ]
    .into_iter()
    .map(|v| {
        let p: ProxyProvider = from_json(v);
        (p.name.clone(), p)
    })
    .collect()
}

fn names<'a>(groups: impl Iterator<Item = &'a Arc<GroupView>>) -> Vec<&'a str> {
    groups.map(|g| g.name()).collect()
}

#[test]
fn view_orders_groups_and_resolves_members() {
    let view = ProxyView::build(TunnelMode::Rule, sample_proxies(), sample_providers());
    assert_eq!(names(view.groups.iter()), ["Main", "Fast", "Backup", "Secret", "Stray", "GLOBAL"]);
    assert_eq!(names(view.visible_groups()), ["Main", "Fast", "Backup", "Stray"]);
    assert_eq!(view.providers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["remote"]);

    let main = view.group("Main").unwrap();
    let members: Vec<_> = main
        .members
        .iter()
        .map(|m| match m {
            Member::Group(p) => format!("group {}", p.name),
            Member::Node(p) => format!("node {} {:?}", p.name, p.provider_name),
            Member::Unresolved(name) => format!("missing {name}"),
        })
        .collect();
    assert_eq!(
        members,
        [
            "group Fast",
            "node Tokyo None",
            "node Osaka None",
            "node Remote 1 Some(\"remote\")",
            "node Remote 2 Some(\"remote\")",
            "node DIRECT None",
            "missing Gone",
        ]
    );
    let testable: Vec<_> = main.members.iter().filter(|m| m.is_testable()).map(Member::name).collect();
    assert_eq!(testable, ["Fast", "Tokyo", "Osaka", "Remote 1", "Remote 2"]);
    assert!(main.member("Gone").is_some_and(|m| m.proxy().is_none()));
    assert_eq!(view.proxies["Remote 1"].provider_name.as_deref(), Some("remote"));

    let global = ProxyView { mode: TunnelMode::Global, ..view.clone() };
    assert_eq!(names(global.visible_groups()), ["GLOBAL"]);
    let direct = ProxyView { mode: TunnelMode::Direct, ..view };
    assert_eq!(direct.visible_groups().count(), 0);

    // 没有 GLOBAL 时按名字排列
    let mut proxies = sample_proxies();
    proxies.remove(GLOBAL);
    let view = ProxyView::build(TunnelMode::Rule, proxies, HashMap::new());
    assert_eq!(names(view.groups.iter()), ["Backup", "Fast", "Main", "Secret", "Stray"]);
    assert!(view.group("Main").unwrap().member("Remote 1").is_some_and(|m| m.proxy().is_none()));
}

#[test]
fn chain_follows_the_selected_members() {
    let view = ProxyView::build(TunnelMode::Rule, sample_proxies(), HashMap::new());
    assert_eq!(view.chain("Main"), ["Fast", "Tokyo"]);
    assert_eq!(view.chain("GLOBAL"), ["DIRECT"]);
    assert_eq!(view.chain("Tokyo"), Vec::<&str>::new());
    assert!(view.chain("Gone").is_empty());

    let mut proxies = sample_proxies();
    proxies.get_mut("Fast").unwrap().now = Some("Main".into());
    let view = ProxyView::build(TunnelMode::Rule, proxies, HashMap::new());
    assert_eq!(view.chain("Main"), ["Fast"]);
}

fn history(at: Timestamp, delay: u32) -> Value {
    json!([{"time": at, "delay": delay}])
}

#[test]
fn delay_map_prefers_the_newer_result() {
    let now = Timestamp::now();
    let hour = SignedDuration::from_hours(1);
    let url = DEFAULT_TEST_URL;
    let old: Proxy = from_json(json!({
        "name": "Tokyo", "type": "Vmess",
        "history": history(now - hour, 0),
        "extra": {FAST_URL: {"alive": true, "history": history(now - hour, 80)}},
    }));
    let store = DelayStore::default();

    // 只有 mihomo 的记录：按 URL 取，0 表示失败
    assert_eq!(store.snapshot().get_at(&old, FAST_URL, now), Some(DelayState::Ms(80)));
    assert_eq!(store.snapshot().get_at(&old, url, now), Some(DelayState::Timeout));
    let blank: Proxy = from_json(json!({"name": "Tokyo", "type": "Vmess"}));
    assert_eq!(store.snapshot().get_at(&blank, url, now), None);

    // 测试中总是显示测试中
    let batch = store.begin(url, ["Tokyo", "Osaka"]);
    let newer: Proxy = from_json(json!({"name": "Tokyo", "type": "Vmess", "history": history(now + hour, 40)}));
    assert_eq!(store.snapshot().get_at(&newer, url, now), Some(DelayState::Testing));
    assert!(store.snapshot().is_testing("Tokyo", url));
    assert!(!store.snapshot().is_testing("Tokyo", FAST_URL));

    // 本地结果比 mihomo 的新时用本地的，反之用 mihomo 的
    batch.finish("Tokyo", DelayState::Ms(120));
    let map = store.snapshot();
    assert_eq!(map.get_at(&old, url, now), Some(DelayState::Ms(120)));
    assert_eq!(map.get_at(&newer, url, now + SignedDuration::from_secs(1)), Some(DelayState::Ms(40)));
    assert_eq!(map.get_at(&old, FAST_URL, now), Some(DelayState::Ms(80)));
    // 30 分钟后本地结果过期
    let later = now + SignedDuration::from_mins(31);
    assert_eq!(map.get_at(&blank, url, later), None);
    assert_eq!(map.get_at(&old, url, later), Some(DelayState::Timeout));

    // 批次结束时清掉没有结果的测试中记录，保留已有结果
    drop(batch);
    let map = store.snapshot();
    assert!(!map.is_testing("Osaka", url));
    let osaka: Proxy = from_json(json!({"name": "Osaka", "type": "Trojan"}));
    assert_eq!(map.get_at(&osaka, url, now), None);
    assert_eq!(map.get_at(&blank, url, now), Some(DelayState::Ms(120)));

    // 唤醒后作废已有结果，测试中的保留
    let running = store.begin(url, ["Osaka"]);
    store.expire_all();
    let map = store.snapshot();
    assert_eq!(map.get_at(&blank, url, now), None);
    assert!(map.is_testing("Osaka", url));
    drop(running);
}

#[test]
fn test_url_priority() {
    let mut settings = cm_config::settings::LatencySettings::default();
    let group: Proxy = from_json(json!({"name": "Fast", "type": "URLTest", "testUrl": FAST_URL}));
    let plain: Proxy = from_json(json!({"name": "Main", "type": "Selector"}));
    assert_eq!(test_url(Some(" http://custom/ "), Some(&group), &settings), "http://custom/");
    assert_eq!(test_url(Some("  "), Some(&group), &settings), FAST_URL);
    assert_eq!(test_url(None, Some(&plain), &settings), settings.test_url);
    settings.test_url = "http://settings/".into();
    assert_eq!(test_url(None, None, &settings), "http://settings/");
    settings.test_url = " ".into();
    assert_eq!(test_url(None, Some(&plain), &settings), DEFAULT_TEST_URL);
}

#[test]
fn arrange_filters_and_sorts_members() {
    let view = ProxyView::build(TunnelMode::Rule, sample_proxies(), sample_providers());
    let main = view.group("Main").unwrap();
    let url = DEFAULT_TEST_URL;
    let store = DelayStore::default();
    let names = |picked: Vec<usize>| picked.into_iter().map(|i| main.members[i].name()).collect::<Vec<_>>();
    let pick = |mode, filter| names(arrange(main, mode, filter, &store.snapshot(), url));

    // 筛选：每个词都要命中名字或类型，不区分大小写
    assert_eq!(pick(SortMode::Default, ""), ["Fast", "Tokyo", "Osaka", "Remote 1", "Remote 2", "DIRECT", "Gone"]);
    assert_eq!(pick(SortMode::Default, "TOK"), ["Tokyo"]);
    assert_eq!(pick(SortMode::Default, "hysteria"), ["Remote 1", "Remote 2"]);
    assert_eq!(pick(SortMode::Default, " osaka  TROJAN "), ["Osaka"]);
    assert!(pick(SortMode::Default, "osaka vmess").is_empty());
    assert!(pick(SortMode::Default, "nothing").is_empty());

    assert_eq!(pick(SortMode::Name, ""), ["DIRECT", "Fast", "Gone", "Osaka", "Remote 1", "Remote 2", "Tokyo"]);

    // 延迟：有结果的从低到高，失败其次，测试中和没有结果的保持原顺序排在最后
    let batch = store.begin(url, ["Tokyo", "Osaka", "Remote 2", "Remote 1"]);
    batch.finish_all([
        ("Tokyo", DelayState::Ms(120)),
        ("Osaka", DelayState::Timeout),
        ("Remote 2", DelayState::Ms(40)),
    ]);
    assert_eq!(pick(SortMode::Delay, ""), ["Remote 2", "Tokyo", "Osaka", "Fast", "Remote 1", "DIRECT", "Gone"]);
    assert_eq!(pick(SortMode::Delay, "o"), ["Remote 2", "Tokyo", "Osaka", "Remote 1", "Gone"]);
}

#[test]
fn natural_order() {
    use std::cmp::Ordering::*;
    assert_eq!(natural_cmp("HK 2", "HK 10"), Less);
    assert_eq!(natural_cmp("节点 10", "节点 9"), Greater);
    assert_eq!(natural_cmp("us-01", "US-1"), Equal);
    assert_eq!(natural_cmp("a", "ab"), Less);
    assert_eq!(natural_cmp("a1b", "a1a"), Greater);
    assert_eq!(natural_cmp("99999999999999999999999", "100000000000000000000000"), Less);
    let mut v = ["n10", "N2", "n1", "m"];
    v.sort_by(|a, b| natural_cmp(a, b));
    assert_eq!(v, ["m", "n1", "N2", "n10"]);
}

/// 假的控制器：数据由测试修改，记录所有写操作和测速请求
#[derive(Default)]
struct Fake {
    mode: Mutex<TunnelMode>,
    proxies: Mutex<HashMap<String, Proxy>>,
    providers: Mutex<HashMap<String, ProxyProvider>>,
    connections: Mutex<Vec<Connection>>,
    /// 名字 → 测速结果；没有的超时
    delays: Mutex<HashMap<String, Delay>>,
    calls: Mutex<Vec<String>>,
    fetches: AtomicUsize,
    fetch_ms: AtomicU64,
    fail_fetch: AtomicBool,
    fail_group: AtomicBool,
    testing: AtomicUsize,
    peak: AtomicUsize,
}

impl Fake {
    fn sample() -> Arc<Self> {
        let fake = Self::default();
        *fake.proxies.lock() = sample_proxies();
        *fake.providers.lock() = sample_providers();
        Arc::new(fake)
    }

    fn call(&self, call: String) {
        self.calls.lock().push(call);
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }

    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }

    fn set_delay(&self, name: &str, delay: Delay) {
        self.delays.lock().insert(name.to_owned(), delay);
    }

    fn set_now(&self, group: &str, name: &str) {
        self.proxies.lock().get_mut(group).unwrap().now = Some(name.to_owned());
    }

    fn api_error(status: u16) -> MihomoError {
        MihomoError::Api { status, message: "fake".into() }
    }

    async fn measure(&self, name: &str) -> cm_mihomo::Result<Delay> {
        let testing = self.testing.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(testing, Ordering::SeqCst);
        tokio::time::sleep(TEST_TIME).await;
        self.testing.fetch_sub(1, Ordering::SeqCst);
        Ok(self.delays.lock().get(name).cloned().unwrap_or(Delay::Timeout))
    }
}

impl ProxyApi for Fake {
    fn configs(&self) -> ApiResult<'_, ClashConfigs> {
        let configs = ClashConfigs { mode: *self.mode.lock(), ..Default::default() };
        Box::pin(std::future::ready(Ok(configs)))
    }

    fn proxies(&self) -> ApiResult<'_, HashMap<String, Proxy>> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        // 取数据的时刻在请求开始时
        let proxies = self.proxies.lock().clone();
        let fail = self.fail_fetch.load(Ordering::SeqCst);
        let wait = Duration::from_millis(self.fetch_ms.load(Ordering::SeqCst));
        Box::pin(async move {
            tokio::time::sleep(wait).await;
            if fail { Err(Self::api_error(500)) } else { Ok(proxies) }
        })
    }

    fn proxy_providers(&self) -> ApiResult<'_, HashMap<String, ProxyProvider>> {
        Box::pin(std::future::ready(Ok(self.providers.lock().clone())))
    }

    fn select<'a>(&'a self, group: &'a str, name: &'a str) -> ApiResult<'a, ()> {
        self.call(format!("select {group} {name}"));
        self.set_now(group, name);
        Box::pin(std::future::ready(Ok(())))
    }

    fn unfix<'a>(&'a self, group: &'a str) -> ApiResult<'a, ()> {
        self.call(format!("unfix {group}"));
        Box::pin(std::future::ready(Ok(())))
    }

    fn proxy_delay<'a>(&'a self, name: &'a str, test: &'a DelayTest) -> ApiResult<'a, Delay> {
        self.call(format!("delay {name} {}", test.url));
        Box::pin(self.measure(name))
    }

    fn provider_proxy_delay<'a>(
        &'a self,
        provider: &'a str,
        name: &'a str,
        test: &'a DelayTest,
    ) -> ApiResult<'a, Delay> {
        self.call(format!("delay {provider}/{name} {}", test.url));
        Box::pin(self.measure(name))
    }

    fn group_delay<'a>(&'a self, group: &'a str, test: &'a DelayTest) -> ApiResult<'a, HashMap<String, u32>> {
        self.call(format!("group-delay {group} {}", test.url));
        Box::pin(async move {
            tokio::time::sleep(TEST_TIME).await;
            if self.fail_group.load(Ordering::SeqCst) {
                return Err(Self::api_error(500));
            }
            let members = self.proxies.lock()[group].all.clone();
            let delays = self.delays.lock();
            let results: HashMap<_, _> = members
                .into_iter()
                .filter_map(|m| match delays.get(&m) {
                    Some(Delay::Ms(ms)) => Some((m, *ms)),
                    _ => None,
                })
                .collect();
            if results.is_empty() { Err(Self::api_error(504)) } else { Ok(results) }
        })
    }

    fn update_proxy_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()> {
        self.call(format!("update {name}"));
        Box::pin(std::future::ready(Ok(())))
    }

    fn healthcheck_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()> {
        self.call(format!("healthcheck {name}"));
        Box::pin(std::future::ready(Ok(())))
    }

    fn connections(&self) -> ApiResult<'_, ConnectionsSnapshot> {
        self.call("connections".into());
        let snapshot = ConnectionsSnapshot {
            download_total: 0,
            upload_total: 0,
            connections: self.connections.lock().clone(),
            memory: 0,
        };
        Box::pin(std::future::ready(Ok(snapshot)))
    }

    fn close_connection<'a>(&'a self, id: &'a str) -> ApiResult<'a, ()> {
        self.call(format!("close {id}"));
        Box::pin(std::future::ready(Ok(())))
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

fn running_since(since: SystemTime) -> Arc<RunState> {
    state(CoreState::Running { mode: RunMode::Sidecar, pid: None, version: "test".into(), since })
}

fn running() -> Arc<RunState> {
    running_since(SystemTime::now())
}

struct Setup {
    fake: Arc<Fake>,
    core: watch::Sender<Arc<RunState>>,
    config: watch::Sender<Option<Arc<RuntimeConfig>>>,
    settings: Arc<ConfigStore<AppSettings>>,
    selections: Arc<Mutex<Vec<(String, String)>>>,
    service: ProxyService,
    _dir: tempfile::TempDir,
}

/// 内核已经在运行，第一次刷新已完成
async fn setup() -> Setup {
    let s = setup_stopped();
    s.core.send_replace(running());
    settle().await;
    s
}

fn setup_stopped() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let (settings, _) = ConfigStore::<AppSettings>::load(dir.path().join("settings.yaml"));
    let settings = Arc::new(settings);
    let fake = Fake::sample();
    let (core, core_rx) = watch::channel(state(CoreState::Stopped));
    let (config, config_rx) = watch::channel(None);
    let selections = Arc::new(Mutex::new(Vec::new()));
    let recorded = selections.clone();
    let service = ProxyService::spawn(
        &Handle::current(),
        ProxyDeps {
            api: fake.clone(),
            core: core_rx,
            config: config_rx,
            settings: settings.clone(),
            record_selection: Box::new(move |g, n| recorded.lock().push((g.to_owned(), n.to_owned()))),
        },
    );
    Setup { fake, core, config, settings, selections, service, _dir: dir }
}

/// 时间是暂停的：先让所有任务跑到空闲，再前进一点
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

fn now_of(service: &ProxyService, group: &str) -> Option<String> {
    service.view().group(group).and_then(|g| g.group.now.clone())
}

#[tokio::test(start_paused = true)]
async fn refresh_follows_core_and_config() {
    let s = setup_stopped();
    settle().await;
    assert_eq!(s.fake.fetches(), 0);
    assert!(s.service.view().groups.is_empty());
    assert_eq!(s.service.refresh().await.unwrap_err().kind, ErrorKind::CoreNotRunning);

    let since = SystemTime::now();
    s.core.send_replace(running_since(since));
    settle().await;
    assert_eq!(s.fake.fetches(), 1);
    assert_eq!(s.service.view().groups.len(), 6);

    // 下发配置后刷新；重载中和同一次运行的状态变化不刷新
    s.config.send_replace(None);
    settle().await;
    assert_eq!(s.fake.fetches(), 2);
    s.core.send_replace(state(CoreState::Reloading { mode: RunMode::Sidecar }));
    settle().await;
    s.core.send_replace(running_since(since));
    settle().await;
    assert_eq!(s.fake.fetches(), 2);

    // 代理页不可见时不定时刷新
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(s.fake.fetches(), 2);
    let page = s.service.keep_fresh();
    settle().await;
    assert_eq!(s.fake.fetches(), 3);
    tokio::time::sleep(REFRESH_INTERVAL * 2).await;
    assert_eq!(s.fake.fetches(), 5);
    // 第二个页面不会再触发立即刷新
    let other = s.service.keep_fresh();
    drop(page);
    settle().await;
    assert_eq!(s.fake.fetches(), 5);
    drop(other);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(s.fake.fetches(), 5);

    // 内核重启后刷新，停止后清空
    s.core.send_replace(running());
    settle().await;
    assert_eq!(s.fake.fetches(), 6);
    s.core.send_replace(state(CoreState::Stopped));
    settle().await;
    assert!(s.service.view().groups.is_empty());
    let _page = s.service.keep_fresh();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(s.fake.fetches(), 6);
}

#[tokio::test(start_paused = true)]
async fn refresh_waits_for_a_fetch_started_after_the_request() {
    let s = setup().await;
    s.fake.fetch_ms.store(1000, Ordering::SeqCst);
    let before = s.fake.fetches();
    let first = s.service.refresh();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // 第一次拉取已经开始，看不到这次修改
    s.fake.set_now("Main", "Osaka");
    let second = s.service.refresh();
    let third = s.service.refresh();
    first.await.unwrap();
    assert_eq!(now_of(&s.service, "Main").as_deref(), Some("Fast"));
    second.await.unwrap();
    third.await.unwrap();
    assert_eq!(now_of(&s.service, "Main").as_deref(), Some("Osaka"));
    // 后两个请求合并成一次
    assert_eq!(s.fake.fetches(), before + 2);

    // 拉取失败：返回错误，保留旧视图
    s.fake.fail_fetch.store(true, Ordering::SeqCst);
    assert_eq!(s.service.refresh().await.unwrap_err().kind, ErrorKind::Controller);
    assert_eq!(s.service.view().groups.len(), 6);
}

#[tokio::test(start_paused = true)]
async fn select_records_and_closes_connections() {
    let s = setup().await;
    *s.fake.connections.lock() = [
        json!({"id": "a", "start": "2026-01-01T00:00:00Z", "chains": ["Tokyo", "Fast", "Main"]}),
        json!({"id": "b", "start": "2026-01-01T00:00:00Z", "chains": ["DIRECT"]}),
        json!({"id": "c", "start": "2026-01-01T00:00:00Z", "chains": ["Osaka", "Main"]}),
    ]
    .into_iter()
    .map(from_json)
    .collect();

    s.service.select("Main", "Osaka").await.unwrap();
    let mut calls = s.fake.take_calls();
    calls[2..].sort();
    assert_eq!(calls, ["select Main Osaka", "connections", "close a", "close c"]);
    assert_eq!(*s.selections.lock(), [("Main".to_owned(), "Osaka".to_owned())]);
    // 返回前已经刷新
    assert_eq!(now_of(&s.service, "Main").as_deref(), Some("Osaka"));

    // URLTest 的选择是固定，不记录；选中的就是当前节点时不关闭连接
    s.service.select("Fast", "Tokyo").await.unwrap();
    assert_eq!(s.fake.take_calls(), ["select Fast Tokyo"]);
    assert_eq!(s.selections.lock().len(), 1);
    s.service.unfix("Fast").await.unwrap();
    assert_eq!(s.fake.take_calls(), ["unfix Fast"]);

    s.settings.update(|s| s.behavior.close_connections_on_switch = false).await.unwrap();
    s.service.select("Main", "Tokyo").await.unwrap();
    assert_eq!(s.fake.take_calls(), ["select Main Tokyo"]);

    s.core.send_replace(state(CoreState::Stopped));
    settle().await;
    assert_eq!(s.service.select("Main", "Osaka").await.unwrap_err().kind, ErrorKind::CoreNotRunning);
    assert!(s.fake.take_calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_proxy_picks_url_and_endpoint() {
    let s = setup().await;
    s.fake.set_delay("Tokyo", Delay::Ms(120));
    s.fake.set_delay("Remote 1", Delay::Ms(300));
    let delays = s.service.delays().subscribe();

    let task = s.service.test_proxy(Some("Fast"), "Tokyo", None);
    settle().await;
    assert!(delays.borrow().is_testing("Tokyo", FAST_URL));
    assert_eq!(task.await.unwrap(), DelayState::Ms(120));
    let tokyo = s.service.view().proxies["Tokyo"].clone();
    assert_eq!(delays.borrow().get(&tokyo, FAST_URL), Some(DelayState::Ms(120)));
    assert_eq!(delays.borrow().get(&tokyo, DEFAULT_TEST_URL), None);

    // provider 中的节点走 provider 的接口
    let state = s.service.test_proxy(Some("Main"), "Remote 1", None).await.unwrap();
    assert_eq!(state, DelayState::Ms(300));
    let state = s.service.test_proxy(None, "Osaka", Some(" http://custom/ ")).await.unwrap();
    assert_eq!(state, DelayState::Timeout);
    assert_eq!(
        s.fake.take_calls(),
        [
            format!("delay Tokyo {FAST_URL}"),
            format!("delay remote/Remote 1 {DEFAULT_TEST_URL}"),
            "delay Osaka http://custom/".to_owned(),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn test_group_tests_members_with_limited_concurrency() {
    let s = setup().await;
    s.settings.update(|s| s.latency.concurrency = 2).await.unwrap();
    s.fake.set_delay("Osaka", Delay::Ms(50));
    s.fake.set_delay("Remote 2", Delay::Failed("refused".into()));
    let fetches = s.fake.fetches();
    let started = Instant::now();

    s.service.test_group("Main", None).await.unwrap();
    let mut calls = s.fake.take_calls();
    calls.sort();
    let url = DEFAULT_TEST_URL;
    let expected = [
        format!("delay Fast {url}"),
        format!("delay Osaka {url}"),
        format!("delay Tokyo {url}"),
        format!("delay remote/Remote 1 {url}"),
        format!("delay remote/Remote 2 {url}"),
    ];
    assert_eq!(calls, expected);
    assert_eq!(s.fake.peak.load(Ordering::SeqCst), 2);
    // 5 个目标，每次 2 个
    assert_eq!(started.elapsed().as_millis() / TEST_TIME.as_millis(), 3);
    assert_eq!(s.fake.fetches(), fetches + 1);

    let view = s.service.view();
    let map = s.service.delays().snapshot();
    let state = |name: &str| map.get(&view.proxies[name], url);
    assert_eq!(state("Osaka"), Some(DelayState::Ms(50)));
    assert_eq!(state("Tokyo"), Some(DelayState::Timeout));
    assert_eq!(state("Remote 2"), Some(DelayState::Failed("refused".into())));
    assert_eq!(state("DIRECT"), None);

    let e = s.service.test_group("Nope", None).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Controller);
}

#[tokio::test(start_paused = true)]
async fn test_group_lets_mihomo_test_url_test_groups() {
    let s = setup().await;
    s.fake.set_delay("Tokyo", Delay::Ms(90));
    let delays = s.service.delays().subscribe();

    s.service.test_group("Fast", None).await.unwrap();
    assert_eq!(s.fake.take_calls(), [format!("group-delay Fast {FAST_URL}")]);
    let view = s.service.view();
    let state = |name: &str| delays.borrow().get(&view.proxies[name], FAST_URL);
    assert_eq!(state("Tokyo"), Some(DelayState::Ms(90)));
    assert_eq!(state("Osaka"), Some(DelayState::Timeout));

    // 全部失败时 mihomo 返回 504，不算错误
    s.fake.delays.lock().clear();
    s.service.test_group("Backup", Some("http://custom/")).await.unwrap();
    let state = |name: &str| delays.borrow().get(&view.proxies[name], "http://custom/");
    assert_eq!(state("Tokyo"), Some(DelayState::Timeout));
    assert_eq!(state("Osaka"), Some(DelayState::Timeout));

    // 其他错误：返回错误，清掉测试中的记录
    s.fake.fail_group.store(true, Ordering::SeqCst);
    let e = s.service.test_group("Fast", Some("http://other/")).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Controller);
    assert!(!delays.borrow().is_testing("Tokyo", "http://other/"));
}

#[tokio::test(start_paused = true)]
async fn dropping_a_group_test_cancels_it() {
    let s = setup().await;
    let delays = s.service.delays().subscribe();
    let task = s.service.test_group("Main", None);
    settle().await;
    assert!(delays.borrow().is_testing("Tokyo", DEFAULT_TEST_URL));
    drop(task);
    settle().await;
    assert!(!delays.borrow().is_testing("Tokyo", DEFAULT_TEST_URL));
    assert_eq!(delays.borrow().get(&s.service.view().proxies["Tokyo"], DEFAULT_TEST_URL), None);
    let fetches = s.fake.fetches();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(s.fake.fetches(), fetches);
}

#[tokio::test(start_paused = true)]
async fn test_all_tests_each_node_once_per_url() {
    let s = setup().await;
    let job = AutoLatencyTest(s.service.clone());
    job.run().await;
    let mut calls = s.fake.take_calls();
    calls.sort();
    let url = DEFAULT_TEST_URL;
    let expected = [
        format!("delay Osaka {FAST_URL}"),
        format!("delay Osaka {url}"),
        format!("delay Tokyo {FAST_URL}"),
        format!("delay Tokyo {url}"),
        format!("delay remote/Remote 1 {url}"),
        format!("delay remote/Remote 2 {url}"),
    ];
    assert_eq!(calls, expected);

    let mut settings = AppSettings::default();
    assert_eq!(job.interval(&settings), None);
    settings.latency.auto_detect = true;
    settings.latency.auto_detect_interval = 5;
    assert_eq!(job.interval(&settings), Some(Duration::from_secs(300)));
    settings.latency.auto_detect_interval = 0;
    assert_eq!(job.interval(&settings), Some(Duration::from_secs(60)));

    // 内核没有运行时什么也不做
    s.core.send_replace(state(CoreState::Stopped));
    settle().await;
    job.run().await;
    assert!(s.fake.take_calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn provider_actions_refresh_afterwards() {
    let s = setup().await;
    let fetches = s.fake.fetches();
    s.service.update_provider("remote").await.unwrap();
    s.service.healthcheck_provider("remote").await.unwrap();
    assert_eq!(s.fake.take_calls(), ["update remote", "healthcheck remote"]);
    assert_eq!(s.fake.fetches(), fetches + 2);
}

#[tokio::test(start_paused = true)]
async fn refresher_exits_with_the_service() {
    let s = setup().await;
    assert_eq!(s.core.receiver_count(), 2);
    let fetches = s.fake.fetches();
    drop(s.service);
    settle().await;
    assert_eq!(s.core.receiver_count(), 0);
    s.core.send_replace(running());
    s.config.send_replace(None);
    settle().await;
    assert_eq!(s.fake.fetches(), fetches);
}
