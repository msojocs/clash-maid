//! 把 `GET /proxies` 的无序 map 整理成界面用的组列表（docs/02-core.md §8.3）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cg_mihomo::{Proxy, ProxyProvider, TunnelMode};

/// mihomo 内置的全局组
pub const GLOBAL: &str = "GLOBAL";

#[derive(Clone, Debug, Default)]
pub struct ProxyView {
    pub mode: TunnelMode,
    /// 全部组，按配置文件中的顺序，GLOBAL 在最后。界面用 [`ProxyView::visible_groups`]。
    pub groups: Vec<Arc<GroupView>>,
    /// 名字 → 节点或组，包括只出现在 provider 中的节点
    pub proxies: HashMap<String, Arc<Proxy>>,
    /// 不含 mihomo 自动生成的 Compatible provider，按名字排序
    pub providers: Vec<Arc<ProxyProvider>>,
}

#[derive(Clone, Debug)]
pub struct GroupView {
    pub group: Arc<Proxy>,
    /// 按配置顺序
    pub members: Vec<Member>,
}

#[derive(Clone, Debug)]
pub enum Member {
    /// 引用另一个组
    Group(Arc<Proxy>),
    /// 节点，包括 DIRECT 等内置出站；来自 provider 时 `provider_name` 有值
    Node(Arc<Proxy>),
    /// 在 `/proxies` 和 provider 中都找不到
    Unresolved(String),
}

impl Member {
    pub fn name(&self) -> &str {
        match self {
            Self::Group(p) | Self::Node(p) => &p.name,
            Self::Unresolved(name) => name,
        }
    }

    pub fn proxy(&self) -> Option<&Arc<Proxy>> {
        match self {
            Self::Group(p) | Self::Node(p) => Some(p),
            Self::Unresolved(_) => None,
        }
    }

    /// 内置出站和找不到的成员测速没有意义
    pub fn is_testable(&self) -> bool {
        self.proxy().is_some_and(|p| !p.kind.is_builtin())
    }
}

impl GroupView {
    pub fn name(&self) -> &str {
        &self.group.name
    }

    pub fn member(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.name() == name)
    }
}

impl ProxyView {
    pub fn build(mode: TunnelMode, proxies: HashMap<String, Proxy>, providers: HashMap<String, ProxyProvider>) -> Self {
        let mut proxies = proxies;
        let mut providers: Vec<_> = providers.into_values().filter(|p| !p.is_compatible()).collect();
        providers.sort_by(|a, b| a.name.cmp(&b.name));
        // 给 provider 节点标上来源；旧版本 mihomo 的 `/proxies` 里可能没有 provider-name
        for provider in &providers {
            for node in &provider.proxies {
                let entry = proxies.entry(node.name.clone()).or_insert_with(|| node.clone());
                entry.provider_name.get_or_insert_with(|| provider.name.clone());
            }
        }
        let proxies: HashMap<_, _> = proxies.into_iter().map(|(name, p)| (name, Arc::new(p))).collect();

        // mihomo 按配置文件的顺序填充 GLOBAL.all；不在其中的组（理论上没有）按名字排在后面
        let mut order: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        let listed = proxies.get(GLOBAL).map(|g| g.all.as_slice()).unwrap_or_default();
        for name in listed {
            if name != GLOBAL && proxies.get(name).is_some_and(|p| p.kind.is_group()) && seen.insert(name.as_str()) {
                order.push(name);
            }
        }
        let mut rest: Vec<&str> = proxies
            .values()
            .filter(|p| p.kind.is_group() && p.name != GLOBAL && !seen.contains(p.name.as_str()))
            .map(|p| p.name.as_str())
            .collect();
        rest.sort_unstable();
        order.extend(rest);
        if proxies.contains_key(GLOBAL) {
            order.push(GLOBAL);
        }

        let groups = order.into_iter().map(|name| Arc::new(group_view(&proxies[name], &proxies))).collect();
        Self { mode, groups, proxies, providers: providers.into_iter().map(Arc::new).collect() }
    }

    /// 按模式应展示的组：规则模式隐藏 `hidden` 组和 GLOBAL，全局模式只有 GLOBAL，直连模式没有
    pub fn visible_groups(&self) -> impl Iterator<Item = &Arc<GroupView>> {
        let mode = self.mode;
        self.groups.iter().filter(move |g| match mode {
            TunnelMode::Rule => g.name() != GLOBAL && !g.group.hidden,
            TunnelMode::Global => g.name() == GLOBAL,
            TunnelMode::Direct => false,
        })
    }

    pub fn group(&self, name: &str) -> Option<&Arc<GroupView>> {
        self.groups.iter().find(|g| g.name() == name)
    }

    /// 从 `group` 开始沿着各组当前选中的成员往下走，直到节点：Main → [Fast, Tokyo]。组之间成环时停下
    pub fn chain<'a>(&'a self, group: &'a str) -> Vec<&'a str> {
        let mut chain = Vec::new();
        let mut seen = HashSet::from([group]);
        let mut current = self.proxies.get(group);
        while let Some(now) = current.and_then(|p| p.now.as_deref()) {
            if !seen.insert(now) {
                break;
            }
            chain.push(now);
            current = self.proxies.get(now).filter(|p| p.kind.is_group());
        }
        chain
    }
}

fn group_view(group: &Arc<Proxy>, proxies: &HashMap<String, Arc<Proxy>>) -> GroupView {
    let members = group
        .all
        .iter()
        .map(|name| match proxies.get(name) {
            Some(p) if p.kind.is_group() => Member::Group(p.clone()),
            Some(p) => Member::Node(p.clone()),
            None => Member::Unresolved(name.clone()),
        })
        .collect();
    GroupView { group: group.clone(), members }
}
