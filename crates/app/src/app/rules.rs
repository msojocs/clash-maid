//! 规则页的数据（docs/06-ui.md §4）：当前配置的规则和规则集，以及标签页、搜索、列宽这些界面状态。
//! 进入页面时拉取；页面开着时，内核启动、重启或重载完成后重新拉取。

use std::collections::HashSet;
use std::sync::Arc;

use cm_core::core::manager::{CoreState, RunState};
use cm_core::{AppCore, CoreError, ErrorKind};
use cm_mihomo::{Rule, RuleProvider};
use gpui_kit::{App, AppContext as _, Context, Entity, Subscription};

use super::columns::TableColumns;
use crate::app::notify;
use crate::models::Live;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Rules,
    Providers,
}

pub struct RulesModel {
    core: AppCore,
    rules: Vec<Rule>,
    /// 按名称排序
    providers: Vec<RuleProvider>,
    tab: Tab,
    query: String,
    /// 筛选之后的规则在 `rules` 里的位置
    rows: Vec<usize>,
    columns: TableColumns,
    /// 至少拉取成功过一次
    loaded: bool,
    /// 每次拉取的编号，只接受最新一次的结果
    fetch_id: u64,
    fetching: bool,
    /// 最近一次拉取失败的错误；成功或重新拉取时清除
    error: Option<CoreError>,
    /// 每收到一次结果加一，用来判断回滚是否过期
    generation: u64,
    /// 正在更新的规则集
    updating: HashSet<String>,
    /// 由“更新全部”发起、尚未完成的规则集；单独更新某一项时不计入
    updating_all_pending: HashSet<String>,
    viewers: usize,
    /// 内核上次是否处于 Running
    running: bool,
    _subscription: Subscription,
}

impl RulesModel {
    pub fn new(core: &AppCore, run: &Entity<Live<Arc<RunState>>>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let running = matches!(run.read(cx).get().core, CoreState::Running { .. });
            Self {
                core: core.clone(),
                rules: Vec::new(),
                providers: Vec::new(),
                tab: Tab::default(),
                query: String::new(),
                rows: Vec::new(),
                columns: TableColumns::load(core, "rules"),
                loaded: false,
                fetch_id: 0,
                fetching: false,
                error: None,
                generation: 0,
                updating: HashSet::new(),
                updating_all_pending: HashSet::new(),
                viewers: 0,
                running,
                _subscription: cx.observe(run, |this: &mut Self, run, cx| {
                    let running = matches!(run.read(cx).get().core, CoreState::Running { .. });
                    // 重载期间是 Reloading，回到 Running 时规则可能已经换了
                    if running && !this.running && this.viewers > 0 {
                        this.refresh(cx);
                    }
                    this.running = running;
                }),
            }
        })
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn providers(&self) -> &[RuleProvider] {
        &self.providers
    }

    pub fn rows(&self) -> &[usize] {
        &self.rows
    }

    /// 筛选之后的第 `row` 条规则
    pub fn row(&self, row: usize) -> Option<&Rule> {
        self.rows.get(row).and_then(|&ix| self.rules.get(ix))
    }

    pub fn loaded(&self) -> bool {
        self.loaded
    }

    pub fn fetching(&self) -> bool {
        self.fetching
    }

    pub fn error(&self) -> Option<&CoreError> {
        self.error.as_ref()
    }

    pub fn updating(&self, provider: &str) -> bool {
        self.updating.contains(provider)
    }

    /// “更新全部”正在进行；单独更新单个规则集时返回 false
    pub fn updating_all(&self) -> bool {
        !self.updating_all_pending.is_empty()
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        self.rearrange(cx);
    }

    pub fn columns(&self) -> &TableColumns {
        &self.columns
    }

    /// 修改列宽，之后通知页面
    pub fn update_columns(&mut self, f: impl FnOnce(&mut TableColumns), cx: &mut Context<Self>) {
        f(&mut self.columns);
        cx.notify();
    }

    /// 页面打开时调用，与 [`Self::release`] 成对
    pub fn acquire(&mut self, cx: &mut Context<Self>) {
        self.viewers += 1;
        if self.viewers == 1 {
            self.refresh(cx);
        }
    }

    pub fn release(&mut self) {
        self.viewers = self.viewers.saturating_sub(1);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.fetch_id += 1;
        let id = self.fetch_id;
        self.fetching = true;
        self.error = None;
        cx.notify();
        let task = self.core.call(|client| async move { futures::try_join!(client.rules(), client.rule_providers()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.fetch_id != id {
                    return;
                }
                this.fetching = false;
                match result {
                    Ok((rules, providers)) => {
                        this.error = None;
                        this.receive(rules, providers.into_values().collect(), cx);
                    }
                    Err(e) if e.kind == ErrorKind::CoreNotRunning => cx.notify(),
                    Err(e) => {
                        this.error = Some(e.clone());
                        cx.notify();
                        notify::core_error(&e, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn receive(&mut self, rules: Vec<Rule>, mut providers: Vec<RuleProvider>, cx: &mut Context<Self>) {
        providers.sort_by(|a, b| a.name.cmp(&b.name));
        self.rules = rules;
        self.providers = providers;
        self.loaded = true;
        self.generation += 1;
        self.rearrange(cx);
    }

    /// 临时停用或恢复第 `ix` 条规则（`rules` 里的位置），内核重载后失效。先改界面，失败时改回来
    pub fn set_disabled(&mut self, ix: usize, disabled: bool, cx: &mut Context<Self>) {
        let Some(rule) = self.rules.get_mut(ix) else {
            return;
        };
        let index = rule.index;
        let Some(extra) = rule.extra.as_mut().filter(|e| e.disabled != disabled) else {
            return;
        };
        extra.disabled = disabled;
        cx.notify();
        let generation = self.generation;
        let task = self.core.call(move |client| async move { client.disable_rules(&[(index, disabled)]).await });
        cx.spawn(async move |this, cx| {
            let Err(e) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                // 期间重新拉取过的话，列表已经是内核的真实状态
                if this.generation == generation
                    && let Some(extra) = this.rules.get_mut(ix).and_then(|r| r.extra.as_mut())
                {
                    extra.disabled = !disabled;
                    cx.notify();
                }
                notify::core_error(&e, cx);
            });
        })
        .detach();
    }

    pub fn update_provider(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.updating.insert(name.to_owned()) {
            return;
        }
        cx.notify();
        let name = name.to_owned();
        let task = self.core.call({
            let name = name.clone();
            move |client| async move { client.update_rule_provider(&name).await }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.updating.remove(&name);
                this.updating_all_pending.remove(&name);
                match result {
                    Ok(()) => this.refresh(cx),
                    Err(e) => {
                        cx.notify();
                        notify::core_error(&e, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn update_all(&mut self, cx: &mut Context<Self>) {
        let names: Vec<_> = self.providers.iter().filter(|p| updatable(p)).map(|p| p.name.clone()).collect();
        for name in names {
            self.updating_all_pending.insert(name.clone());
            self.update_provider(&name, cx);
        }
        cx.notify();
    }

    fn rearrange(&mut self, cx: &mut Context<Self>) {
        self.rows = filter(&self.rules, &self.query);
        cx.notify();
    }
}

/// 内联的规则集没有来源可以重新读取
pub fn updatable(provider: &RuleProvider) -> bool {
    matches!(provider.vehicle_type.as_str(), "HTTP" | "File")
}

/// 按搜索词（不区分大小写）筛选，返回位置，保持规则原来的顺序
pub fn filter(rules: &[Rule], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    // 配置里写 DOMAIN-SUFFIX，内核给的类型是 DomainSuffix
    let kind = query.replace(['-', '_'], "");
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| query.is_empty() || matches(rule, &query, &kind))
        .map(|(ix, _)| ix)
        .collect()
}

fn matches(rule: &Rule, query: &str, kind: &str) -> bool {
    rule.kind.to_lowercase().contains(kind)
        || [&rule.payload, &rule.proxy].into_iter().any(|field| field.to_lowercase().contains(query))
}

/// 规则集按名称筛选
pub fn filter_providers<'a>(providers: &'a [RuleProvider], query: &str) -> Vec<&'a RuleProvider> {
    let query = query.trim().to_lowercase();
    providers.iter().filter(|p| query.is_empty() || p.name.to_lowercase().contains(&query)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(index: usize, kind: &str, payload: &str, proxy: &str) -> Rule {
        Rule { index, kind: kind.into(), payload: payload.into(), proxy: proxy.into(), size: -1, extra: None }
    }

    #[test]
    fn filters_in_order() {
        let rules = [
            rule(0, "DomainSuffix", "Example.com", "Proxy"),
            rule(1, "GeoIP", "CN", "DIRECT"),
            rule(2, "Match", "", "Proxy"),
        ];
        assert_eq!(filter(&rules, ""), [0, 1, 2]);
        assert_eq!(filter(&rules, " example "), [0]);
        assert_eq!(filter(&rules, "direct"), [1]);
        assert_eq!(filter(&rules, "PROXY"), [0, 2]);
        assert_eq!(filter(&rules, "geoip"), [1]);
        // 按配置里的写法搜类型
        assert_eq!(filter(&rules, "domain-suffix"), [0]);
        assert_eq!(filter(&rules, "GEO_IP"), [1]);
        assert!(filter(&rules, "nothing").is_empty());
    }
}
