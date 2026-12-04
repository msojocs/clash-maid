//! 首页的数据（docs/06-ui.md §4）：最近十分钟的速率曲线、当前节点卡片选中的组、IP 信息。
//! 速率每推送一次取一个点（约每秒一次），首页没有打开时也在取，回到首页时曲线是连续的。
//! 内核没有运行时没有推送，曲线停在原处。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cg_core::ipinfo::IpInfo;
use cg_core::proxies::{DelayState, GroupView, ProxyView};
use cg_core::{AppCore, CoreError};
use cg_mihomo::Traffic;
use gpui_kit::{App, AppContext as _, Context, Entity, SharedString, Subscription, Task};

use crate::app::notify;
use crate::models::Live;

/// 曲线上的点数，每秒一个
pub const HISTORY_LEN: usize = 600;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    /// 取样的时刻，补齐用的空点为空
    pub time: SharedString,
    pub up: u64,
    pub down: u64,
}

/// 最近 [`HISTORY_LEN`] 次取样，旧的在前
#[derive(Debug, Default)]
pub struct History {
    samples: VecDeque<Sample>,
}

impl History {
    pub fn push(&mut self, sample: Sample) {
        if self.samples.len() == HISTORY_LEN {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// 前面补上空点凑满 [`HISTORY_LEN`]，曲线从右边长出来
    pub fn padded(&self) -> Vec<Sample> {
        let missing = HISTORY_LEN - self.samples.len();
        std::iter::repeat_n(Sample::default(), missing).chain(self.samples.iter().cloned()).collect()
    }
}

/// IP 信息查询过这么久后，再打开卡片时重新查询
const IP_STALE: Duration = Duration::from_secs(10 * 60);

/// IP 信息卡片的查询结果。内核重启后出口可能变了，清空重新查询。
#[derive(Default)]
pub struct IpLookup {
    pub info: Option<IpInfo>,
    /// 最近一次查询失败；之前查到的结果还保留
    pub error: Option<CoreError>,
    /// 最近一次查询完成的时刻
    pub updated: Option<SystemTime>,
    /// 查询时内核的启动时刻
    core_since: Option<SystemTime>,
    task: Option<Task<()>>,
    loading: bool,
}

impl IpLookup {
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// 是否要（重新）查询：内核重启过、没有查过或结果过期、`force`；正在查询时不重复
    fn wants(&self, since: SystemTime, force: bool, now: SystemTime) -> bool {
        if self.core_since != Some(since) {
            return true;
        }
        let stale = self.updated.is_none_or(|t| now.duration_since(t).is_ok_and(|d| d >= IP_STALE));
        !self.loading && (force || stale)
    }
}

pub struct HomeModel {
    core: AppCore,
    history: History,
    /// 当前节点卡片上选的组
    group: Option<String>,
    ip: IpLookup,
    /// IP 信息卡片不显示 IP，记在 state.yaml
    ip_hidden: bool,
    /// 网站测试卡片最近一次测速结果，按 URL 保存
    site_results: HashMap<String, DelayState>,
    /// 由“测试全部网站”发起、尚未完成的 URL；单独点击某个网站时不计入
    all_sites_pending: HashSet<String>,
    /// 首页当前节点卡片正在执行“测速本组”的组名
    testing_groups: HashMap<String, Task<()>>,
    _sampler: Subscription,
}

impl HomeModel {
    pub fn new(core: &AppCore, traffic: &Entity<Live<Traffic>>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx: &mut Context<Self>| Self {
            core: core.clone(),
            history: History::default(),
            group: None,
            ip: IpLookup::default(),
            ip_hidden: core.app_state().borrow().hide_ip,
            site_results: HashMap::new(),
            all_sites_pending: HashSet::new(),
            testing_groups: HashMap::new(),
            // 内核每秒推送一次速率，每次推送取一个点
            _sampler: cx.observe(traffic, |this, traffic, cx| {
                let traffic = *traffic.read(cx).get();
                let time = jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string().into();
                this.history.push(Sample { time, up: traffic.up, down: traffic.down });
                cx.notify();
            }),
        })
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    /// 选过的组还能看到就用它，否则用第一个可见的组
    pub fn group<'a>(&self, view: &'a ProxyView) -> Option<&'a Arc<GroupView>> {
        pick_group(view, self.group.as_deref())
    }

    pub fn set_group(&mut self, group: String, cx: &mut Context<Self>) {
        self.group = Some(group);
        cx.notify();
    }

    pub fn ip(&self) -> &IpLookup {
        &self.ip
    }

    /// 内核这次运行（`since` 是它的启动时刻）还没有查过或结果过期时查询出口 IP；`force` 时总是查询
    pub fn lookup_ip(&mut self, since: SystemTime, force: bool, cx: &mut Context<Self>) {
        if !self.ip.wants(since, force, SystemTime::now()) {
            return;
        }
        if self.ip.core_since != Some(since) {
            // 换掉上一次运行的查询，旧的结果不再显示
            self.ip = IpLookup { core_since: Some(since), ..Default::default() };
        }
        self.ip.loading = true;
        let task = self.core.ip_info();
        self.ip.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let ip = &mut this.ip;
                ip.loading = false;
                ip.updated = Some(SystemTime::now());
                match result {
                    Ok(info) => {
                        ip.info = Some(info);
                        ip.error = None;
                    }
                    Err(e) => ip.error = Some(e),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn ip_hidden(&self) -> bool {
        self.ip_hidden
    }

    pub fn set_ip_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        self.ip_hidden = hidden;
        self.core.update_state(move |state| state.hide_ip = hidden).detach();
        cx.notify();
    }

    pub fn is_testing_group(&self, name: &str) -> bool {
        self.testing_groups.contains_key(name)
    }

    pub fn test_group(&mut self, name: String, cx: &mut Context<Self>) {
        if self.testing_groups.contains_key(&name) {
            return;
        }
        let task = self.core.proxies().test_group(&name, None);
        let key = name.clone();
        self.testing_groups.insert(
            name,
            cx.spawn(async move |this, cx| {
                let _ = task.await;
                let _ = this.update(cx, |this, cx| {
                    this.testing_groups.remove(&key);
                    cx.notify();
                });
            }),
        );
        cx.notify();
    }

    pub fn site_result(&self, url: &str) -> Option<&DelayState> {
        self.site_results.get(url)
    }

    /// “测试全部网站”正在进行；单独测试某个网站时返回 false
    pub fn is_testing_all_sites(&self) -> bool {
        !self.all_sites_pending.is_empty()
    }

    /// 正在测试的网址不重复发起
    pub fn test_site(&mut self, url: String, cx: &mut Context<Self>) {
        if self.site_results.get(&url) == Some(&DelayState::Testing) {
            return;
        }
        self.site_results.insert(url.clone(), DelayState::Testing);
        cx.notify();
        let task = self.core.test_site(url.clone());
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(result) => result,
                Err(e) => DelayState::Failed(format!("{}: {}", notify::error_title(&e), e.detail)),
            };
            let _ = this.update(cx, |this, cx| {
                this.all_sites_pending.remove(&url);
                this.site_results.insert(url, result);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn test_all_sites(&mut self, urls: Vec<String>, cx: &mut Context<Self>) {
        for url in urls {
            self.all_sites_pending.insert(url.clone());
            self.test_site(url, cx);
        }
        cx.notify();
    }
}

fn pick_group<'a>(view: &'a ProxyView, chosen: Option<&str>) -> Option<&'a Arc<GroupView>> {
    chosen.and_then(|name| view.visible_groups().find(|g| g.name() == name)).or_else(|| view.visible_groups().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: u64) -> Sample {
        Sample { time: n.to_string().into(), up: n, down: n * 2 }
    }

    #[test]
    fn keeps_the_latest_samples() {
        let mut history = History::default();
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert!(padded.iter().all(|s| *s == Sample::default()));

        history.push(sample(1));
        history.push(sample(2));
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert_eq!(padded[HISTORY_LEN - 2..], [sample(1), sample(2)]);
        assert_eq!(padded[HISTORY_LEN - 3], Sample::default());

        for n in 3..=HISTORY_LEN as u64 + 5 {
            history.push(sample(n));
        }
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert_eq!(padded[0], sample(6));
        assert_eq!(padded[HISTORY_LEN - 1], sample(HISTORY_LEN as u64 + 5));
    }

    #[test]
    fn looks_up_the_ip_again_when_needed() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let later = start + Duration::from_secs(5);
        let mut ip = IpLookup::default();
        assert!(ip.wants(start, false, later));

        ip.core_since = Some(start);
        ip.loading = true;
        // 正在查询时不重复，内核重启了就重新查
        assert!(!ip.wants(start, true, later));
        assert!(ip.wants(later, false, later));

        ip.loading = false;
        ip.updated = Some(later);
        assert!(!ip.wants(start, false, later + Duration::from_secs(60)));
        assert!(ip.wants(start, true, later + Duration::from_secs(60)));
        assert!(ip.wants(start, false, later + IP_STALE));
        // 系统时间往回调了，不算过期
        assert!(!ip.wants(start, false, start));
    }

    #[test]
    fn picks_a_visible_group() {
        use cg_mihomo::{Proxy, TunnelMode};
        use serde_json::json;

        let proxies = [
            json!({"name": "A", "type": "Vmess"}),
            json!({"name": "Main", "type": "Selector", "now": "A", "all": ["A"]}),
            json!({"name": "Other", "type": "Selector", "now": "A", "all": ["A"]}),
            json!({"name": "Secret", "type": "Selector", "now": "A", "all": ["A"], "hidden": true}),
            json!({"name": "GLOBAL", "type": "Selector", "now": "A", "all": ["Main", "Other", "Secret"]}),
        ]
        .into_iter()
        .map(|v| {
            let p: Proxy = serde_json::from_value(v).unwrap();
            (p.name.clone(), p)
        })
        .collect::<std::collections::HashMap<_, _>>();
        let name = |g: Option<&Arc<GroupView>>| g.map(|g| g.name().to_owned());

        let view = ProxyView::build(TunnelMode::Rule, proxies.clone(), Default::default());
        assert_eq!(name(pick_group(&view, None)).as_deref(), Some("Main"));
        assert_eq!(name(pick_group(&view, Some("Other"))).as_deref(), Some("Other"));
        // 隐藏的组和不存在的组都退回第一个
        assert_eq!(name(pick_group(&view, Some("Secret"))).as_deref(), Some("Main"));
        assert_eq!(name(pick_group(&view, Some("Gone"))).as_deref(), Some("Main"));

        let view = ProxyView::build(TunnelMode::Global, proxies.clone(), Default::default());
        assert_eq!(name(pick_group(&view, Some("Main"))).as_deref(), Some("GLOBAL"));
        let view = ProxyView::build(TunnelMode::Direct, proxies, Default::default());
        assert!(pick_group(&view, Some("Main")).is_none());
    }
}
