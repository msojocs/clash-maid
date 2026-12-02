//! 代理组与节点（docs/02-core.md §8.3–§8.4）：聚合视图、选择节点、延迟测试、provider 操作。
//!
//! 视图由一个刷新任务维护：内核启动、配置下发、选择节点、测速之后刷新，代理页可见时每 15 秒刷新。
//! 同时到达的刷新请求合并成一次。

mod arrange;
mod delay;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cg_config::{AppSettings, ConfigStore};
use cg_mihomo::{
    ClashConfigs, ConnectionsSnapshot, Delay, DelayTest, MihomoClient, MihomoError, Proxy, ProxyKind, ProxyProvider,
};
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::Instant;

pub use self::arrange::{SortMode, arrange, natural_cmp};
use self::delay::delay_test;
pub use self::delay::{DEFAULT_TEST_URL, DELAY_TTL, DelayMap, DelayState, DelayStore, test_url};
pub use self::view::{GLOBAL, GroupView, Member, ProxyView};
use crate::core::manager::{CoreState, RunState};
use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::scheduler::PeriodicJob;
use crate::runtime::RuntimeConfig;
use crate::streams::Subscription;
use crate::task::{CoreTask, cancellable};

/// 代理页可见时的刷新间隔
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
/// 切换节点后同时关闭的连接数
const CLOSE_CONCURRENCY: usize = 8;

type ApiResult<'a, T> = BoxFuture<'a, cg_mihomo::Result<T>>;

/// 用到的控制器接口。测试中用假的实现代替内核。
pub trait ProxyApi: Send + Sync + 'static {
    fn configs(&self) -> ApiResult<'_, ClashConfigs>;
    fn proxies(&self) -> ApiResult<'_, HashMap<String, Proxy>>;
    fn proxy_providers(&self) -> ApiResult<'_, HashMap<String, ProxyProvider>>;
    fn select<'a>(&'a self, group: &'a str, name: &'a str) -> ApiResult<'a, ()>;
    fn unfix<'a>(&'a self, group: &'a str) -> ApiResult<'a, ()>;
    fn proxy_delay<'a>(&'a self, name: &'a str, test: &'a DelayTest) -> ApiResult<'a, Delay>;
    fn provider_proxy_delay<'a>(
        &'a self,
        provider: &'a str,
        name: &'a str,
        test: &'a DelayTest,
    ) -> ApiResult<'a, Delay>;
    fn group_delay<'a>(&'a self, group: &'a str, test: &'a DelayTest) -> ApiResult<'a, HashMap<String, u32>>;
    fn update_proxy_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()>;
    fn healthcheck_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()>;
    fn connections(&self) -> ApiResult<'_, ConnectionsSnapshot>;
    fn close_connection<'a>(&'a self, id: &'a str) -> ApiResult<'a, ()>;
}

impl ProxyApi for MihomoClient {
    fn configs(&self) -> ApiResult<'_, ClashConfigs> {
        Box::pin(MihomoClient::configs(self))
    }

    fn proxies(&self) -> ApiResult<'_, HashMap<String, Proxy>> {
        Box::pin(MihomoClient::proxies(self))
    }

    fn proxy_providers(&self) -> ApiResult<'_, HashMap<String, ProxyProvider>> {
        Box::pin(MihomoClient::proxy_providers(self))
    }

    fn select<'a>(&'a self, group: &'a str, name: &'a str) -> ApiResult<'a, ()> {
        Box::pin(MihomoClient::select(self, group, name))
    }

    fn unfix<'a>(&'a self, group: &'a str) -> ApiResult<'a, ()> {
        Box::pin(MihomoClient::unfix(self, group))
    }

    fn proxy_delay<'a>(&'a self, name: &'a str, test: &'a DelayTest) -> ApiResult<'a, Delay> {
        Box::pin(MihomoClient::proxy_delay(self, name, test))
    }

    fn provider_proxy_delay<'a>(
        &'a self,
        provider: &'a str,
        name: &'a str,
        test: &'a DelayTest,
    ) -> ApiResult<'a, Delay> {
        Box::pin(MihomoClient::provider_proxy_delay(self, provider, name, test))
    }

    fn group_delay<'a>(&'a self, group: &'a str, test: &'a DelayTest) -> ApiResult<'a, HashMap<String, u32>> {
        Box::pin(MihomoClient::group_delay(self, group, test))
    }

    fn update_proxy_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()> {
        Box::pin(MihomoClient::update_proxy_provider(self, name))
    }

    fn healthcheck_provider<'a>(&'a self, name: &'a str) -> ApiResult<'a, ()> {
        Box::pin(MihomoClient::healthcheck_provider(self, name))
    }

    fn connections(&self) -> ApiResult<'_, ConnectionsSnapshot> {
        Box::pin(MihomoClient::connections(self))
    }

    fn close_connection<'a>(&'a self, id: &'a str) -> ApiResult<'a, ()> {
        Box::pin(MihomoClient::close_connection(self, id))
    }
}

pub struct ProxyDeps {
    pub api: Arc<dyn ProxyApi>,
    pub core: watch::Receiver<Arc<RunState>>,
    /// 当前运行时配置，每次下发成功后变化
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    pub settings: Arc<ConfigStore<AppSettings>>,
    /// 记录 Selector 组的选择，由 AppCore 接到 `ProfileService::record_selection`
    pub record_selection: Box<dyn Fn(&str, &str) + Send + Sync>,
}

/// 所有句柄释放后刷新任务退出
#[derive(Clone)]
pub struct ProxyService {
    inner: Arc<Inner>,
}

struct Inner {
    rt: Handle,
    api: Arc<dyn ProxyApi>,
    core: watch::Receiver<Arc<RunState>>,
    settings: Arc<ConfigStore<AppSettings>>,
    record_selection: Box<dyn Fn(&str, &str) + Send + Sync>,
    view: watch::Receiver<Arc<ProxyView>>,
    delays: DelayStore,
    /// 请求刷新的序号
    requests: watch::Sender<u64>,
    done: watch::Receiver<Done>,
    /// 可见的代理页数
    visible: watch::Sender<usize>,
}

/// 完成的刷新：请求序号和结果
type Done = (u64, Option<CoreError>);

/// 测速目标：名字和所属的 provider
type Target = (String, Option<String>);

impl ProxyService {
    pub fn spawn(rt: &Handle, deps: ProxyDeps) -> Self {
        let (view_tx, view) = watch::channel(Arc::default());
        let (requests, requests_rx) = watch::channel(0);
        let (done_tx, done) = watch::channel((0, None));
        let (visible, visible_rx) = watch::channel(0);
        let refresher = Refresher {
            api: deps.api.clone(),
            core: deps.core.clone(),
            config: deps.config,
            requests: requests_rx,
            visible: visible_rx,
            view: view_tx,
            done: done_tx,
        };
        rt.spawn(refresher.run());
        Self {
            inner: Arc::new(Inner {
                rt: rt.clone(),
                api: deps.api,
                core: deps.core,
                settings: deps.settings,
                record_selection: deps.record_selection,
                view,
                delays: DelayStore::default(),
                requests,
                done,
                visible,
            }),
        }
    }

    pub fn view(&self) -> Arc<ProxyView> {
        self.inner.view.borrow().clone()
    }

    /// 内核不在运行时为空视图
    pub fn subscribe(&self) -> watch::Receiver<Arc<ProxyView>> {
        self.inner.view.clone()
    }

    pub fn delays(&self) -> &DelayStore {
        &self.inner.delays
    }

    /// 代理页可见期间持有：开始持有时立即刷新，之后每 15 秒刷新
    pub fn keep_fresh(&self) -> Subscription<()> {
        self.inner.visible.send_modify(|n| *n += 1);
        let inner = self.inner.clone();
        Subscription::new((), move || inner.visible.send_modify(|n| *n -= 1))
    }

    pub fn refresh(&self) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.refresh().await })
    }

    /// 选择节点。Selector 组的选择会记到当前订阅上，重载或重启后恢复。
    pub fn select(&self, group: &str, name: &str) -> CoreTask<()> {
        let (inner, group, name) = (self.inner.clone(), group.to_owned(), name.to_owned());
        CoreTask::spawn(&self.inner.rt, async move { inner.select(&group, &name).await })
    }

    /// 解除 URLTest / Fallback 组的固定选择
    pub fn unfix(&self, group: &str) -> CoreTask<()> {
        let (inner, group) = (self.inner.clone(), group.to_owned());
        CoreTask::spawn(&self.inner.rt, async move {
            inner.ensure_running()?;
            inner.api.unfix(&group).await?;
            inner.refresh().await
        })
    }

    /// 测试一个节点或组。`group` 是界面上节点所在的组，用来确定测试 URL。
    pub fn test_proxy(&self, group: Option<&str>, name: &str, custom_url: Option<&str>) -> CoreTask<DelayState> {
        let inner = self.inner.clone();
        let (group, name, custom_url) = (group.map(str::to_owned), name.to_owned(), custom_url.map(str::to_owned));
        CoreTask::spawn(&self.inner.rt, async move {
            inner.test_proxy(group.as_deref(), &name, custom_url.as_deref()).await
        })
    }

    /// 测试组的所有成员。drop 返回的任务会取消测试。
    pub fn test_group(&self, group: &str, custom_url: Option<&str>) -> CoreTask<()> {
        let inner = self.inner.clone();
        let (group, custom_url) = (group.to_owned(), custom_url.map(str::to_owned));
        CoreTask::spawn_cancellable(&self.inner.rt, |token| async move {
            cancellable(&token, inner.test_group(&group, custom_url.as_deref())).await
        })
    }

    /// 测试所有组里的节点，每个节点按所在组的测试 URL 只测一次。drop 返回的任务会取消测试。
    pub fn test_all(&self) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, |token| async move { cancellable(&token, inner.test_all()).await })
    }

    pub fn update_provider(&self, name: &str) -> CoreTask<()> {
        let (inner, name) = (self.inner.clone(), name.to_owned());
        CoreTask::spawn(&self.inner.rt, async move {
            inner.ensure_running()?;
            inner.api.update_proxy_provider(&name).await?;
            inner.refresh().await
        })
    }

    /// 对 provider 的全部节点做健康检查，结果记在 mihomo 的历史里
    pub fn healthcheck_provider(&self, name: &str) -> CoreTask<()> {
        let (inner, name) = (self.inner.clone(), name.to_owned());
        CoreTask::spawn(&self.inner.rt, async move {
            inner.ensure_running()?;
            inner.api.healthcheck_provider(&name).await?;
            inner.refresh().await
        })
    }
}

impl Inner {
    fn ensure_running(&self) -> Result<()> {
        if self.core.borrow().core.is_running() { Ok(()) } else { Err(not_running()) }
    }

    /// 等到请求之后开始的一次刷新完成
    async fn refresh(&self) -> Result<()> {
        let mut generation = 0;
        self.requests.send_modify(|n| {
            *n += 1;
            generation = *n;
        });
        let mut done = self.done.clone();
        let error = match done.wait_for(|(finished, _)| *finished >= generation).await {
            Ok(done) => done.1.clone(),
            Err(_) => Some(CoreError::cancelled()),
        };
        error.map_or(Ok(()), Err)
    }

    async fn select(&self, group: &str, name: &str) -> Result<()> {
        self.ensure_running()?;
        let (kind, previous) = match self.view.borrow().group(group) {
            Some(g) => (Some(g.group.kind.clone()), g.group.now.clone()),
            None => (None, None),
        };
        self.api.select(group, name).await?;
        if kind == Some(ProxyKind::Selector) {
            (self.record_selection)(group, name);
        }
        if previous.as_deref() != Some(name)
            && self.settings.get().behavior.close_connections_on_switch
            && let Err(e) = self.close_connections_via(group).await
        {
            tracing::warn!("cannot close connections through {group}: {e}");
        }
        self.refresh().await
    }

    /// 关闭经过该组的连接，让它们按新的选择重新建立。连接可能已经自己关闭了，关闭失败不算错误。
    async fn close_connections_via(&self, group: &str) -> Result<()> {
        let snapshot = self.api.connections().await?;
        let ids: Vec<String> =
            snapshot.connections.into_iter().filter(|c| c.chains.iter().any(|g| g == group)).map(|c| c.id).collect();
        futures::stream::iter(&ids)
            .for_each_concurrent(CLOSE_CONCURRENCY, |id| async move {
                let _ = self.api.close_connection(id).await;
            })
            .await;
        Ok(())
    }

    async fn test_proxy(&self, group: Option<&str>, name: &str, custom_url: Option<&str>) -> Result<DelayState> {
        self.ensure_running()?;
        let settings = self.settings.get();
        let (url, provider) = {
            let view = self.view.borrow();
            let group = group.and_then(|g| view.group(g));
            let url = test_url(custom_url, group.map(|g| &*g.group), &settings.latency);
            (url, view.proxies.get(name).and_then(|p| p.provider_name.clone()))
        };
        let test = delay_test(url, &settings.latency);
        let batch = self.delays.begin(&test.url, [name]);
        let state = self.measure(name, provider.as_deref(), &test).await;
        batch.finish(name, state.clone());
        Ok(state)
    }

    async fn test_group(&self, name: &str, custom_url: Option<&str>) -> Result<()> {
        self.ensure_running()?;
        let Some(group) = self.view.borrow().group(name).cloned() else {
            return Err(CoreError::new(ErrorKind::Controller, format!("proxy group {name} does not exist")));
        };
        let settings = self.settings.get();
        let test = delay_test(test_url(custom_url, Some(&group.group), &settings.latency), &settings.latency);
        let targets: Vec<Target> = group
            .members
            .iter()
            .filter(|m| m.is_testable())
            .map(|m| (m.name().to_owned(), m.proxy().and_then(|p| p.provider_name.clone())))
            .collect();
        match group.group.kind {
            // 让 mihomo 自己测，它会借此重新选择节点
            ProxyKind::UrlTest | ProxyKind::Fallback => self.test_through_group(name, &targets, &test).await?,
            _ => self.test_each(&targets, &test, settings.latency.concurrency).await,
        }
        self.refresh().await
    }

    async fn test_all(&self) -> Result<()> {
        self.ensure_running()?;
        let view = self.view.borrow().clone();
        let settings = self.settings.get();
        let mut seen = HashSet::new();
        let mut by_url: Vec<(String, Vec<Target>)> = Vec::new();
        for group in &view.groups {
            let url = test_url(None, Some(&group.group), &settings.latency);
            let index = match by_url.iter().position(|(u, _)| *u == url) {
                Some(i) => i,
                None => {
                    by_url.push((url.clone(), Vec::new()));
                    by_url.len() - 1
                }
            };
            for member in &group.members {
                if let Member::Node(p) = member
                    && !p.kind.is_builtin()
                    && seen.insert((url.clone(), p.name.clone()))
                {
                    by_url[index].1.push((p.name.clone(), p.provider_name.clone()));
                }
            }
        }
        for (url, targets) in by_url {
            self.test_each(&targets, &delay_test(url, &settings.latency), settings.latency.concurrency).await;
        }
        self.refresh().await
    }

    async fn test_each(&self, targets: &[Target], test: &DelayTest, concurrency: u32) {
        if targets.is_empty() {
            return;
        }
        let batch = self.delays.begin(&test.url, targets.iter().map(|(name, _)| name.as_str()));
        futures::stream::iter(targets)
            .for_each_concurrent(concurrency.max(1) as usize, |(name, provider)| {
                let batch = &batch;
                async move {
                    let state = self.measure(name, provider.as_deref(), test).await;
                    batch.finish(name, state);
                }
            })
            .await;
    }

    async fn test_through_group(&self, group: &str, targets: &[Target], test: &DelayTest) -> Result<()> {
        let batch = self.delays.begin(&test.url, targets.iter().map(|(name, _)| name.as_str()));
        let results = match self.api.group_delay(group, test).await {
            Ok(results) => results,
            // 全部失败时 mihomo 返回 504
            Err(MihomoError::Api { status: 504, .. }) => HashMap::new(),
            Err(e) => return Err(e.into()),
        };
        batch.finish_all(targets.iter().map(|(name, _)| {
            let state = match results.get(name) {
                Some(&ms) if ms > 0 => DelayState::Ms(ms),
                _ => DelayState::Timeout,
            };
            (name.as_str(), state)
        }));
        Ok(())
    }

    /// provider 中的节点走 provider 的健康检查接口
    async fn measure(&self, name: &str, provider: Option<&str>, test: &DelayTest) -> DelayState {
        let result = match provider {
            Some(provider) => self.api.provider_proxy_delay(provider, name, test).await,
            None => self.api.proxy_delay(name, test).await,
        };
        result.map_or_else(|e| DelayState::Failed(e.to_string()), DelayState::from)
    }
}

fn not_running() -> CoreError {
    CoreError::new(ErrorKind::CoreNotRunning, "the core is not running")
}

struct Refresher {
    api: Arc<dyn ProxyApi>,
    core: watch::Receiver<Arc<RunState>>,
    config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    requests: watch::Receiver<u64>,
    visible: watch::Receiver<usize>,
    view: watch::Sender<Arc<ProxyView>>,
    done: watch::Sender<Done>,
}

impl Refresher {
    async fn run(mut self) {
        // 这次运行的启动时间；变化说明内核（重新）启动了
        let mut epoch: Option<SystemTime> = None;
        let mut dirty = false;
        let mut visible = false;
        let mut last = Instant::now();
        loop {
            match &self.core.borrow_and_update().core {
                CoreState::Running { since, .. } if epoch != Some(*since) => {
                    epoch = Some(*since);
                    dirty = true;
                }
                CoreState::Running { .. } | CoreState::Reloading { .. } => {}
                _ => {
                    if epoch.take().is_some() {
                        self.view.send_replace(Arc::default());
                    }
                }
            }
            if dirty {
                dirty = false;
                self.refresh(epoch.is_some()).await;
                last = Instant::now();
            }
            let tick = (visible && epoch.is_some()).then(|| last + REFRESH_INTERVAL);
            let now = Instant::now();
            tokio::select! {
                changed = self.core.changed() => if changed.is_err() { return },
                changed = self.config.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    dirty = true;
                }
                changed = self.requests.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    dirty = true;
                }
                changed = self.visible.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now_visible = *self.visible.borrow_and_update() > 0;
                    // 代理页刚打开
                    dirty |= now_visible && !visible;
                    visible = now_visible;
                }
                () = tokio::time::sleep_until(tick.unwrap_or(now)), if tick.is_some() => dirty = true,
            }
        }
    }

    async fn refresh(&mut self, running: bool) {
        let generation = *self.requests.borrow_and_update();
        let error = if running {
            match self.fetch().await {
                Ok(view) => {
                    self.view.send_replace(Arc::new(view));
                    None
                }
                Err(e) => {
                    tracing::debug!("cannot refresh proxies: {e}");
                    Some(e)
                }
            }
        } else {
            Some(not_running())
        };
        self.done.send_replace((generation, error));
    }

    async fn fetch(&self) -> Result<ProxyView> {
        let (configs, proxies, providers) =
            futures::try_join!(self.api.configs(), self.api.proxies(), self.api.proxy_providers())?;
        Ok(ProxyView::build(configs.mode, proxies, providers))
    }
}

/// 定时测速（`latency.auto_detect`），注册到 UpdateScheduler
pub struct AutoLatencyTest(pub ProxyService);

impl PeriodicJob for AutoLatencyTest {
    fn interval(&self, settings: &AppSettings) -> Option<Duration> {
        let latency = &settings.latency;
        latency.auto_detect.then(|| Duration::from_secs(u64::from(latency.auto_detect_interval.max(1)) * 60))
    }

    fn run(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            match self.0.inner.test_all().await {
                Err(e) if e.kind != ErrorKind::CoreNotRunning => tracing::warn!("auto latency test failed: {e}"),
                _ => {}
            }
        })
    }
}

#[cfg(test)]
mod tests;
