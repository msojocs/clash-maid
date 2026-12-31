//! profiles.yaml：订阅与增强项的元数据（docs/05-profiles.md §1–2），格式与 CVR 兼容。

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;

use rand::Rng;
use rand::distr::Alphanumeric;
use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml_ng::Mapping;

use crate::store::Persist;

/// 全局 Merge 增强的 uid，对所有订阅生效
pub const GLOBAL_MERGE: &str = "Merge";
/// 全局 Script 增强的 uid
pub const GLOBAL_SCRIPT: &str = "Script";

pub const MERGE_TEMPLATE: &str = "\
# Merge: keys in this file are merged into the profile.
# Mappings are merged recursively, lists and scalars are replaced,
# `dns` is merged one level deep and `hosts` is replaced as a whole.
";

pub const SCRIPT_TEMPLATE: &str = "\
// Script: receives the merged profile and returns the config to use.
// Only console.log / info / warn / error are available.
function main(config, profileName) {
  return config;
}
";

/// rules / proxies / groups 序列增强
pub const SEQ_TEMPLATE: &str = "\
prepend: []
append: []
delete: []
";

/// 新建的空白本地配置
pub const LOCAL_TEMPLATE: &str = "\
proxies: []
proxy-groups: []
rules: []
";

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Uid(String);

impl Uid {
    /// 前缀 + 11 位随机字母数字
    pub fn generate(kind: &ProfileKind) -> Self {
        let mut uid = String::with_capacity(12);
        if let Some(prefix) = kind.prefix() {
            uid.push(prefix);
        }
        uid.extend(rand::rng().sample_iter(Alphanumeric).take(11).map(char::from));
        Self(uid)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_global(&self) -> bool {
        self.0 == GLOBAL_MERGE || self.0 == GLOBAL_SCRIPT
    }
}

impl From<&str> for Uid {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<String> for Uid {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl Borrow<str> for Uid {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for Uid {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Uid {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for Uid {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Uid {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProfileKind {
    Remote,
    #[default]
    Local,
    Merge,
    Script,
    Rules,
    Proxies,
    Groups,
    /// 新版本或其他客户端写入的类型，原样保留
    Other(String),
}

impl ProfileKind {
    /// 订阅绑定的五种增强，顺序与 `ProfileOption` 中的字段一致
    pub const ENHANCEMENTS: [ProfileKind; 5] =
        [ProfileKind::Merge, ProfileKind::Script, ProfileKind::Rules, ProfileKind::Proxies, ProfileKind::Groups];

    pub fn as_str(&self) -> &str {
        match self {
            Self::Remote => "remote",
            Self::Local => "local",
            Self::Merge => "merge",
            Self::Script => "script",
            Self::Rules => "rules",
            Self::Proxies => "proxies",
            Self::Groups => "groups",
            Self::Other(s) => s,
        }
    }

    pub fn prefix(&self) -> Option<char> {
        Some(match self {
            Self::Remote => 'R',
            Self::Local => 'L',
            Self::Merge => 'm',
            Self::Script => 's',
            Self::Rules => 'r',
            Self::Proxies => 'p',
            Self::Groups => 'g',
            Self::Other(_) => return None,
        })
    }

    pub fn extension(&self) -> &'static str {
        if *self == Self::Script { "js" } else { "yaml" }
    }

    /// 可以作为“当前订阅”的类型
    pub fn is_profile(&self) -> bool {
        matches!(self, Self::Remote | Self::Local)
    }

    pub fn is_enhancement(&self) -> bool {
        matches!(self, Self::Merge | Self::Script | Self::Rules | Self::Proxies | Self::Groups)
    }

    /// 新建文件时的初始内容
    pub fn template(&self) -> &'static str {
        match self {
            Self::Merge => MERGE_TEMPLATE,
            Self::Script => SCRIPT_TEMPLATE,
            Self::Rules | Self::Proxies | Self::Groups => SEQ_TEMPLATE,
            Self::Remote | Self::Local | Self::Other(_) => LOCAL_TEMPLATE,
        }
    }
}

impl From<String> for ProfileKind {
    fn from(s: String) -> Self {
        match s.as_str() {
            "remote" => Self::Remote,
            "local" => Self::Local,
            "merge" => Self::Merge,
            "script" => Self::Script,
            "rules" => Self::Rules,
            "proxies" => Self::Proxies,
            "groups" => Self::Groups,
            _ => Self::Other(s),
        }
    }
}

impl From<ProfileKind> for String {
    fn from(kind: ProfileKind) -> Self {
        match kind {
            ProfileKind::Other(s) => s,
            other => other.as_str().to_owned(),
        }
    }
}

impl Serialize for ProfileKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProfileKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<String>::deserialize(deserializer)?.map(Self::from).unwrap_or_default())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profiles {
    pub current: Option<Uid>,
    #[serde(deserialize_with = "nullable")]
    pub items: Vec<ProfileItem>,
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl Persist for Profiles {
    const VERSION: u32 = 1;

    fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for item in &self.items {
            if item.uid.as_str().is_empty() {
                return Err("profile item without uid".into());
            }
            if !seen.insert(item.uid.as_str()) {
                return Err(format!("duplicate profile uid {}", item.uid));
            }
            if !is_safe_file_name(&item.file) {
                return Err(format!("profile {}: invalid file name {:?}", item.uid, item.file));
            }
        }
        if let Some(current) = &self.current {
            match self.find(current) {
                Some(item) if item.kind.is_profile() => {}
                Some(_) => return Err(format!("{current} cannot be used as the current profile")),
                None => return Err(format!("current profile {current} does not exist")),
            }
        }
        Ok(())
    }
}

impl Profiles {
    pub fn find(&self, uid: &str) -> Option<&ProfileItem> {
        self.items.iter().find(|i| i.uid == uid)
    }

    pub fn find_mut(&mut self, uid: &str) -> Option<&mut ProfileItem> {
        self.items.iter_mut().find(|i| i.uid == uid)
    }

    pub fn current_item(&self) -> Option<&ProfileItem> {
        self.current.as_ref().and_then(|uid| self.find(uid))
    }

    /// 修正手工编辑或旧版本留下的问题：去掉没有 uid 或重复的项，修正不安全的文件名，
    /// 清除指向不存在订阅的 `current`。返回是否有改动。
    pub fn normalize(&mut self) -> bool {
        let before = self.clone();
        let mut seen = HashSet::new();
        self.items.retain(|item| !item.uid.as_str().is_empty() && seen.insert(item.uid.clone()));
        for item in &mut self.items {
            if !is_safe_file_name(&item.file) {
                item.file = default_file_name(&item.uid, &item.kind);
            }
        }
        if self.current.as_ref().is_some_and(|uid| !self.find(uid).is_some_and(|i| i.kind.is_profile())) {
            self.current = None;
        }
        *self != before
    }

    /// 确保全局 Merge / Script 存在，返回新加入的项（调用者负责创建文件）
    pub fn ensure_globals(&mut self) -> Vec<ProfileItem> {
        let mut added = Vec::new();
        for (uid, kind, name) in
            [(GLOBAL_MERGE, ProfileKind::Merge, "Global Merge"), (GLOBAL_SCRIPT, ProfileKind::Script, "Global Script")]
        {
            if self.find(uid).is_none() {
                let item = ProfileItem::with_uid(uid.into(), kind, name);
                self.items.push(item.clone());
                added.push(item);
            }
        }
        added
    }

    /// 加入一个订阅及其五个配套增强项，返回所有新项（调用者负责创建文件）
    pub fn add_with_companions(&mut self, mut item: ProfileItem) -> Vec<ProfileItem> {
        let companions = if item.kind.is_profile() { item.create_companions() } else { Vec::new() };
        self.items.push(item.clone());
        self.items.extend(companions.iter().cloned());
        let mut added = vec![item];
        added.extend(companions);
        added
    }

    /// 删除一项及其配套增强项，返回被删除的项（调用者负责删除文件）。不能删除当前订阅和全局增强。
    pub fn remove(&mut self, uid: &str) -> Result<Vec<ProfileItem>, String> {
        let item = self.find(uid).ok_or_else(|| format!("profile {uid} does not exist"))?;
        if self.current.as_ref().is_some_and(|c| c == uid) {
            return Err("cannot delete the current profile".into());
        }
        if item.uid.is_global() {
            return Err("cannot delete a global enhancement".into());
        }
        let mut doomed: HashSet<String> = HashSet::from([uid.to_owned()]);
        doomed.extend(item.option.chain().map(|(_, u)| u.as_str().to_owned()));
        // 仍被其他订阅引用的增强项保留
        let still_used: HashSet<&str> = self
            .items
            .iter()
            .filter(|i| !doomed.contains(i.uid.as_str()))
            .flat_map(|i| i.option.chain().map(|(_, u)| u.as_str()))
            .collect();
        doomed.retain(|u| u == uid || !(still_used.contains(u.as_str()) || u == GLOBAL_MERGE || u == GLOBAL_SCRIPT));
        let (removed, kept) =
            std::mem::take(&mut self.items).into_iter().partition(|i| doomed.contains(i.uid.as_str()));
        self.items = kept;
        Ok(removed)
    }

    /// 按给定顺序重排，未列出的项保持原有相对顺序并排在后面
    pub fn reorder(&mut self, uids: &[Uid]) {
        let mut rest = std::mem::take(&mut self.items);
        let mut ordered = Vec::with_capacity(rest.len());
        for uid in uids {
            if let Some(pos) = rest.iter().position(|i| i.uid == *uid) {
                ordered.push(rest.remove(pos));
            }
        }
        ordered.extend(rest);
        self.items = ordered;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileItem {
    #[serde(deserialize_with = "nullable")]
    pub uid: Uid,
    #[serde(rename = "type")]
    pub kind: ProfileKind,
    #[serde(deserialize_with = "nullable")]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// 秒级时间戳
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<SubscriptionUsage>,
    /// 每个 Selector 组上次选择的节点
    #[serde(deserialize_with = "nullable", skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<Selected>,
    /// 链式代理节点顺序：从入口节点到出口节点（至少 2 个节点时生效）
    #[serde(deserialize_with = "nullable", skip_serializing_if = "Vec::is_empty")]
    pub proxy_chain: Vec<String>,
    /// 集合代理配置：将多个节点组合成负载均衡 / 故障转移 / 自动测速代理组（至少 2 个节点时生效）
    #[serde(default, skip_serializing_if = "ProxyPool::is_empty")]
    pub proxy_pool: ProxyPool,
    #[serde(deserialize_with = "nullable", skip_serializing_if = "ProfileOption::is_empty")]
    pub option: ProfileOption,
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl ProfileItem {
    pub fn new(kind: ProfileKind, name: impl Into<String>) -> Self {
        Self::with_uid(Uid::generate(&kind), kind, name)
    }

    fn with_uid(uid: Uid, kind: ProfileKind, name: impl Into<String>) -> Self {
        let file = default_file_name(&uid, &kind);
        Self { uid, kind, name: name.into(), file, ..Default::default() }
    }

    /// 为订阅创建五个配套增强项，并把它们写进 `option`
    pub fn create_companions(&mut self) -> Vec<ProfileItem> {
        ProfileKind::ENHANCEMENTS
            .into_iter()
            .map(|kind| {
                let item = ProfileItem::new(kind.clone(), format!("{} ({})", self.name, kind.as_str()));
                *self.option.slot_mut(&kind).expect("enhancement kind has a slot") = Some(item.uid.clone());
                item
            })
            .collect()
    }

    /// 记录 Selector 组的选择，已有记录时覆盖
    pub fn set_selected(&mut self, group: &str, now: &str) {
        match self.selected.iter_mut().find(|s| s.name == group) {
            Some(s) => s.now = now.to_owned(),
            None => self.selected.push(Selected { name: group.to_owned(), now: now.to_owned() }),
        }
    }

    /// 设置链式代理节点（入口 → … → 出口）；去重去空后不足 2 个节点时视为关闭
    pub fn set_proxy_chain(&mut self, nodes: impl IntoIterator<Item = String>) {
        let chain = normalize_proxy_chain(nodes);
        self.proxy_chain = if chain.len() >= 2 { chain } else { Vec::new() };
    }

    /// 设置集合代理；去重去空后不足 2 个节点时视为关闭（清空节点列表）
    pub fn set_proxy_pool(&mut self, pool: ProxyPool) {
        self.proxy_pool = pool.normalized();
    }
}

/// 集合代理自动生成的代理组名称
pub const PROXY_POOL_GROUP: &str = "集合代理";

/// 集合代理切换方式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyPoolMode {
    #[default]
    LoadBalance,
    Fallback,
    UrlTest,
}

impl ProxyPoolMode {
    pub const ALL: [Self; 3] = [Self::LoadBalance, Self::Fallback, Self::UrlTest];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LoadBalance => "load-balance",
            Self::Fallback => "fallback",
            Self::UrlTest => "url-test",
        }
    }
}

/// 负载均衡策略（仅 `ProxyPoolMode::LoadBalance` 使用）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoadBalanceStrategy {
    #[default]
    ConsistentHashing,
    RoundRobin,
    StickySessions,
}

impl LoadBalanceStrategy {
    pub const ALL: [Self; 3] = [Self::ConsistentHashing, Self::RoundRobin, Self::StickySessions];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConsistentHashing => "consistent-hashing",
            Self::RoundRobin => "round-robin",
            Self::StickySessions => "sticky-sessions",
        }
    }
}

/// 集合代理配置
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ProxyPool {
    pub mode: ProxyPoolMode,
    pub strategy: LoadBalanceStrategy,
    #[serde(deserialize_with = "nullable", skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
}

impl ProxyPool {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn is_active(&self) -> bool {
        self.nodes.len() >= 2
    }

    /// 清理节点列表：去空、去重、排除集合代理自身；不足 2 个节点时清空节点列表
    pub fn normalized(mut self) -> Self {
        let nodes: Vec<String> =
            normalize_proxy_chain(self.nodes).into_iter().filter(|n| n != PROXY_POOL_GROUP).collect();
        self.nodes = if nodes.len() >= 2 { nodes } else { Vec::new() };
        self
    }
}

/// 清理链式代理节点列表：去掉空白和重复项，保持原有顺序
pub fn normalize_proxy_chain(nodes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for node in nodes {
        let name = node.trim();
        if !name.is_empty() && seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    }
    out
}

pub fn default_file_name(uid: &Uid, kind: &ProfileKind) -> String {
    format!("{uid}.{}", kind.extension())
}

/// `file` 会被拼接到 profiles 目录下，必须是单纯的文件名
pub fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0']) && !name.starts_with('.')
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Selected {
    #[serde(deserialize_with = "nullable")]
    pub name: String,
    #[serde(deserialize_with = "nullable")]
    pub now: String,
}

/// `subscription-userinfo` 头中的流量信息
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionUsage {
    pub upload: u64,
    pub download: u64,
    pub total: u64,
    /// 秒级时间戳，0 表示不限期
    pub expire: u64,
}

impl SubscriptionUsage {
    pub fn used(&self) -> u64 {
        self.upload.saturating_add(self.download)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileOption {
    /// `None` 表示使用全局默认值
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// 通过系统代理下载
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with_proxy: Option<bool>,
    /// 通过本应用的内核下载
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_proxy: Option<bool>,
    /// 分钟；0 表示不自动更新
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_interval: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danger_accept_invalid_certs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_auto_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<Uid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<Uid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<Uid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxies: Option<Uid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Uid>,
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl ProfileOption {
    pub const DEFAULT_TIMEOUT_SECONDS: u64 = 20;

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// 绑定的增强项，按 merge、script、rules、proxies、groups 的顺序
    pub fn chain(&self) -> impl Iterator<Item = (ProfileKind, &Uid)> {
        ProfileKind::ENHANCEMENTS.into_iter().filter_map(|kind| {
            let uid = self.slot(&kind)?.as_ref()?;
            Some((kind, uid))
        })
    }

    pub fn slot(&self, kind: &ProfileKind) -> Option<&Option<Uid>> {
        Some(match kind {
            ProfileKind::Merge => &self.merge,
            ProfileKind::Script => &self.script,
            ProfileKind::Rules => &self.rules,
            ProfileKind::Proxies => &self.proxies,
            ProfileKind::Groups => &self.groups,
            _ => return None,
        })
    }

    pub fn slot_mut(&mut self, kind: &ProfileKind) -> Option<&mut Option<Uid>> {
        Some(match kind {
            ProfileKind::Merge => &mut self.merge,
            ProfileKind::Script => &mut self.script,
            ProfileKind::Rules => &mut self.rules,
            ProfileKind::Proxies => &mut self.proxies,
            ProfileKind::Groups => &mut self.groups,
            _ => return None,
        })
    }

    pub fn timeout_seconds(&self) -> u64 {
        self.timeout_seconds.filter(|t| *t > 0).unwrap_or(Self::DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn allow_auto_update(&self) -> bool {
        self.allow_auto_update.unwrap_or(true)
    }
}

/// `null` 视为默认值（CVR 写出的文件中常见）
fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
current: R0000000001
items:
  - uid: R0000000001
    type: remote
    name: Example
    file: R0000000001.yaml
    url: https://example.invalid/sub
    updated: 1764662400
    extra: { upload: 1, download: 2, total: 10, expire: 0 }
    selected:
      - { name: Select, now: node-a }
    option:
      user_agent: null
      update_interval: 1440
      merge: m0000000001
      script: s0000000001
      some_future_option: x
    color: red
  - { uid: m0000000001, type: merge, name: null, file: m0000000001.yaml, desc: null }
  - { uid: s0000000001, type: script, name: s, file: s0000000001.js }
  - { uid: X0000000001, type: fancy, name: f, file: X0000000001.yaml }
"#;

    #[test]
    fn parse_cvr_style_file() {
        let profiles: Profiles = serde_yaml_ng::from_str(SAMPLE).unwrap();
        assert!(profiles.validate().is_ok());
        let current = profiles.current_item().unwrap();
        assert_eq!(current.kind, ProfileKind::Remote);
        assert_eq!(current.extra.unwrap().used(), 3);
        assert_eq!(current.option.update_interval, Some(1440));
        assert!(current.option.unknown.contains_key("some_future_option"));
        assert!(current.unknown.contains_key("color"));
        let chain: Vec<_> = current.option.chain().map(|(k, u)| (k, u.as_str().to_owned())).collect();
        assert_eq!(chain, [(ProfileKind::Merge, "m0000000001".into()), (ProfileKind::Script, "s0000000001".into())]);
        assert_eq!(profiles.find("m0000000001").unwrap().name, "");
        assert_eq!(profiles.find("X0000000001").unwrap().kind, ProfileKind::Other("fancy".into()));

        let text = serde_yaml_ng::to_string(&profiles).unwrap();
        assert!(text.contains("type: fancy") && text.contains("color: red"));
        let back: Profiles = serde_yaml_ng::from_str(&text).unwrap();
        assert_eq!(back, profiles);
    }

    #[test]
    fn uids_and_companions() {
        let uid = Uid::generate(&ProfileKind::Remote);
        assert_eq!(uid.as_str().len(), 12);
        assert!(uid.as_str().starts_with('R'));

        let mut profiles = Profiles::default();
        assert_eq!(profiles.ensure_globals().len(), 2);
        assert!(profiles.ensure_globals().is_empty());
        assert_eq!(profiles.find(GLOBAL_SCRIPT).unwrap().file, "Script.js");

        let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "mine"));
        assert_eq!(added.len(), 6);
        let main = &added[0];
        assert_eq!(main.option.chain().count(), 5);
        let script = main.option.script.as_ref().unwrap();
        assert!(profiles.find(script).unwrap().file.ends_with(".js"));
        assert!(profiles.validate().is_ok());

        let uid = main.uid.clone();
        profiles.current = Some(uid.clone());
        assert!(profiles.remove(&uid).is_err());
        assert!(profiles.remove(GLOBAL_MERGE).is_err());
        profiles.current = None;
        let removed = profiles.remove(&uid).unwrap();
        assert_eq!(removed.len(), 6);
        assert_eq!(profiles.items.len(), 2);
    }

    #[test]
    fn shared_enhancement_is_kept() {
        let mut profiles = Profiles::default();
        let a = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "a"));
        let shared = a[0].option.merge.clone().unwrap();
        let mut b = ProfileItem::new(ProfileKind::Local, "b");
        b.option.merge = Some(shared.clone());
        profiles.items.push(b);
        let removed = profiles.remove(&a[0].uid).unwrap();
        assert_eq!(removed.len(), 5);
        assert!(profiles.find(&shared).is_some());
    }

    #[test]
    fn normalize_and_validate() {
        let mut profiles: Profiles = serde_yaml_ng::from_str(
            r#"
current: gone
items:
  - { uid: L1, type: local, file: ../../etc/passwd }
  - { uid: L1, type: local, file: dup.yaml }
  - { type: local, file: nouid.yaml }
"#,
        )
        .unwrap();
        assert!(profiles.validate().is_err());
        assert!(profiles.normalize());
        assert!(profiles.current.is_none());
        assert_eq!(profiles.items.len(), 1);
        assert_eq!(profiles.items[0].file, "L1.yaml");
        assert!(profiles.validate().is_ok());
        assert!(!profiles.normalize());

        profiles.current = Some(GLOBAL_MERGE.into());
        profiles.ensure_globals();
        assert!(profiles.validate().is_err(), "an enhancement cannot be current");
    }

    #[test]
    fn reorder_and_selected() {
        let mut profiles = Profiles::default();
        for name in ["a", "b", "c"] {
            profiles.items.push(ProfileItem::new(ProfileKind::Local, name));
        }
        let c = profiles.items[2].uid.clone();
        profiles.reorder(&[c]);
        let names: Vec<_> = profiles.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["c", "a", "b"]);

        let item = &mut profiles.items[0];
        item.set_selected("G", "x");
        item.set_selected("G", "y");
        assert_eq!(item.selected, [Selected { name: "G".into(), now: "y".into() }]);
    }

    #[test]
    fn file_names() {
        assert!(is_safe_file_name("R123.yaml"));
        for bad in ["", "..", ".hidden", "a/b", "a\\b", "C:x"] {
            assert!(!is_safe_file_name(bad), "{bad}");
        }
    }
}
