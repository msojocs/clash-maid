//! 运行时配置生成：增强管道（docs/04-config.md §6）。
//!
//! [`enhance`] 是纯函数，订阅和增强项文件由调用方预先读好，除执行脚本外没有 IO。
//! 任何一个增强项失败都只跳过它本身，错误记在该增强项的日志里，管道总能产出配置。

mod authority;
mod merge;
mod normalize;
mod script;
pub mod seq;
mod trial;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

pub use merge::merge_into;
pub use script::{ScriptError, ScriptLimits, ScriptRun, check_pac, run_script};
pub use trial::{Delta, KeyChange, ScriptTrial, Shape, try_script};

use crate::base::CONTROLLER_KEYS;
use crate::dns::DnsConfig;
use crate::profile::{PROXY_POOL_GROUP, ProxyPool, ProxyPoolMode, Uid};
use crate::settings::AppSettings;
use crate::yaml;
use authority::Authority;

/// 一个增强项及其文件内容
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainItem {
    pub uid: Uid,
    pub text: String,
}

/// 当前订阅绑定的增强项
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileChain {
    pub merge: Option<ChainItem>,
    pub script: Option<ChainItem>,
    pub rules: Option<ChainItem>,
    pub proxies: Option<ChainItem>,
    pub groups: Option<ChainItem>,
    /// 链式代理节点顺序：入口 → … → 出口（至少 2 个节点时为后续节点注入 `dialer-proxy`）
    pub proxy_chain: Vec<String>,
    /// 集合代理配置（至少 2 个节点时自动生成集合代理组并加入可选组）
    pub proxy_pool: ProxyPool,
}

/// 全局 Merge（uid `Merge`）和全局 Script（uid `Script`）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalChain {
    pub merge: Option<ChainItem>,
    pub script: Option<ChainItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadedProfile {
    pub uid: Uid,
    pub name: String,
    pub config: Mapping,
}

/// 应用自己连接内核所用的本地控制器
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalController {
    /// Linux：`external-controller-unix`
    Unix(PathBuf),
    /// Windows：`external-controller-pipe`
    Pipe(String),
}

pub struct EnhanceInput<'a> {
    pub profile: Option<LoadedProfile>,
    pub chain: ProfileChain,
    pub global: GlobalChain,
    /// clash-base.yaml
    pub base: &'a Mapping,
    pub settings: &'a AppSettings,
    /// dns.yaml，只在覆写开启并且通过确认时使用
    pub dns: &'a DnsConfig,
    pub controller: &'a LocalController,
    pub script_limits: ScriptLimits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChainLogLevel {
    Log,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainLog {
    pub level: ChainLogLevel,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsOverrideState {
    /// 设置中没有开启覆写
    Disabled,
    Applied,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnhanceOutput {
    pub config: Mapping,
    /// 订阅和增强项中出现过、且仍在最终配置中的顶层键，供“运行时配置”页高亮
    pub exists_keys: BTreeSet<String>,
    /// 每个增强项的日志：console 输出、错误、被忽略的修改
    pub chain_logs: BTreeMap<Uid, Vec<ChainLog>>,
    /// 增强项修改了、但被设置强制改回的字段（`a.b` 形式）
    pub discarded_keys: Vec<String>,
    pub dns_override: DnsOverrideState,
    /// 规范化阶段对配置做的修正
    pub warnings: Vec<String>,
}

pub fn enhance(input: EnhanceInput<'_>) -> EnhanceOutput {
    let (mut pipeline, steps) = Pipeline::prepare(input);
    for step in &steps {
        pipeline.run(step);
    }
    pipeline.finish()
}

/// 第 9、10 步中的一项
struct Step {
    item: ChainItem,
    script: bool,
}

/// 执行到第 8 步之后的状态，之后逐个执行增强项
struct Pipeline {
    config: Mapping,
    profile_name: String,
    logs: ChainLogs,
    exists_keys: BTreeSet<String>,
    warnings: Vec<String>,
    dns_override: DnsOverrideState,
    authority: Authority,
    proxy_chain: Vec<String>,
    proxy_pool: ProxyPool,
    latency_test_url: String,
    script_limits: ScriptLimits,
}

impl Pipeline {
    /// 第 1–8 步，返回第 9、10 步要执行的增强项：全局增强，然后是订阅增强
    fn prepare(input: EnhanceInput<'_>) -> (Self, Vec<Step>) {
        let EnhanceInput { profile, chain, global, base, settings, dns, controller, script_limits } = input;
        let mut logs = ChainLogs::default();

        // 1. 载入
        let (profile_name, mut config) = match profile {
            Some(p) => (p.name, p.config),
            None => (String::new(), Mapping::new()),
        };
        let dns_override =
            if settings.dns.enable_override { DnsOverrideState::Applied } else { DnsOverrideState::Disabled };

        // 2. 序列增强
        for (item, target) in [
            (&chain.rules, seq::Target::Rules),
            (&chain.proxies, seq::Target::Proxies),
            (&chain.groups, seq::Target::Groups),
        ] {
            let Some(item) = item else { continue };
            match seq::SeqPatch::parse(&item.text) {
                Ok(patch) => {
                    for warning in seq::apply(&mut config, target, &patch) {
                        logs.push(&item.uid, ChainLogLevel::Warn, warning);
                    }
                }
                Err(e) => logs.push(&item.uid, ChainLogLevel::Error, format!("skipped: {e}")),
            }
        }

        // 3. 记录键
        let exists_keys = config.keys().filter_map(Value::as_str).map(str::to_owned).collect();

        // 4. 合入基础配置
        merge_base(&mut config, base, settings, controller);

        // 5. 内置脚本
        if settings.behavior.builtin_enhance {
            split_hysteria_alpn(&mut config);
        }

        // 6. TUN
        use_tun(&mut config, settings.tun.enable);

        // 7. DNS 覆写
        let dns_paths =
            if dns_override == DnsOverrideState::Applied { apply_dns_override(&mut config, dns) } else { Vec::new() };

        // 8. 记录权威字段
        let authority = Authority::capture(&config, authority::paths(base, dns_paths));

        let proxy_chain = chain.proxy_chain;
        let proxy_pool = chain.proxy_pool;
        let latency_test_url = settings.latency.test_url.clone();
        let steps = [(global.merge, false), (global.script, true), (chain.merge, false), (chain.script, true)];
        let steps = steps.into_iter().filter_map(|(item, script)| Some(Step { item: item?, script })).collect();
        let pipeline = Self {
            config,
            profile_name,
            logs,
            exists_keys,
            warnings: Vec::new(),
            dns_override,
            authority,
            proxy_chain,
            proxy_pool,
            latency_test_url,
            script_limits,
        };
        (pipeline, steps)
    }

    /// 第 9、10 步中的一项
    fn run(&mut self, step: &Step) {
        let item = &step.item;
        let before = self.authority.read(&self.config);
        if step.script {
            let run = script::run_script(&item.text, &self.config, &self.profile_name, &self.script_limits);
            for log in run.logs {
                self.logs.push(&item.uid, log.level, log.message);
            }
            match run.result {
                Ok(result) => {
                    self.exists_keys.extend(changed_keys(&self.config, &result));
                    self.config = result;
                }
                Err(e) => self.logs.push(&item.uid, ChainLogLevel::Error, format!("skipped: {e}")),
            }
        } else {
            match yaml::parse_mapping(&item.text) {
                Ok(patch) => {
                    let keys = merge_into(&mut self.config, patch);
                    self.exists_keys.extend(keys);
                }
                Err(e) => self.logs.push(&item.uid, ChainLogLevel::Error, format!("skipped: {e}")),
            }
        }
        for message in ignored_changes(&self.authority, &before, &self.config) {
            self.logs.push(&item.uid, ChainLogLevel::Warn, message);
        }
    }

    /// 第 11、12 步
    fn finish(self) -> EnhanceOutput {
        let Self {
            mut config,
            logs,
            mut exists_keys,
            mut warnings,
            dns_override,
            authority,
            proxy_chain,
            proxy_pool,
            latency_test_url,
            ..
        } = self;

        // 11. 强制权威字段
        let discarded_keys = authority.enforce(&mut config);

        // 链式代理：为链中除入口外的每个节点写入上一跳的 `dialer-proxy`
        apply_proxy_chain(&mut config, &proxy_chain, &mut warnings);

        // 集合代理：生成自动切换代理组（负载均衡 / 故障转移 / 自动测速）并注入可选组
        apply_proxy_pool(&mut config, &proxy_pool, &latency_test_url, &mut warnings);

        // 12. 规范化
        normalize::normalize(&mut config, &mut warnings);

        // 被脚本删掉或被设置移除的键在最终配置中没有对应的行，不必高亮
        exists_keys.retain(|k| config.contains_key(k.as_str()));

        EnhanceOutput { config, exists_keys, chain_logs: logs.0, discarded_keys, dns_override, warnings }
    }
}

/// 增强项对权威字段的修改，之后会被改回
fn ignored_changes(authority: &Authority, before: &[Option<Value>], config: &Mapping) -> Vec<String> {
    let paths = authority.changed(before, config);
    paths.into_iter().map(|path| format!("ignored change to `{path}`: controlled by app settings")).collect()
}

#[derive(Default)]
struct ChainLogs(BTreeMap<Uid, Vec<ChainLog>>);

impl ChainLogs {
    fn push(&mut self, uid: &Uid, level: ChainLogLevel, message: String) {
        self.0.entry(uid.clone()).or_default().push(ChainLog { level, message });
    }
}

/// 第 4 步：clash-base.yaml 覆盖订阅，然后按设置处理端口和控制器
fn merge_base(config: &mut Mapping, base: &Mapping, settings: &AppSettings, controller: &LocalController) {
    for (key, value) in base {
        let Some(name) = key.as_str() else { continue };
        if name == "version" || CONTROLLER_KEYS.contains(&name) {
            continue;
        }
        if name == "tun" {
            // 只覆盖用户填写了的子键，其余沿用订阅的
            let tun = yaml::mapping_mut(config, "tun");
            for (k, v) in value.as_mapping().into_iter().flatten() {
                if !yaml::is_blank(v) {
                    tun.insert(k.clone(), v.clone());
                }
            }
            continue;
        }
        config.insert(key.clone(), value.clone());
    }

    let ports = &settings.core.ports;
    let linux = !cfg!(windows);
    for (enabled, key) in [
        (ports.mixed, "mixed-port"),
        (ports.socks, "socks-port"),
        (ports.http, "port"),
        (ports.redir && linux, "redir-port"),
        (ports.tproxy && linux, "tproxy-port"),
    ] {
        if !enabled {
            config.shift_remove(key);
        }
    }

    for key in CONTROLLER_KEYS {
        config.shift_remove(*key);
    }
    match controller {
        LocalController::Unix(path) => {
            config.insert("external-controller-unix".into(), path.to_string_lossy().into_owned().into());
        }
        LocalController::Pipe(name) => {
            config.insert("external-controller-pipe".into(), name.clone().into());
        }
    }

    let ec = &settings.core.external_controller;
    if !ec.enable {
        config.insert("external-controller".into(), "".into());
        return;
    }
    config.insert("external-controller".into(), ec.listen.clone().into());
    if !ec.secret.is_empty() {
        config.insert("secret".into(), ec.secret.clone().into());
    }
    let mut cors = Mapping::new();
    cors.insert(
        "allow-origins".into(),
        Value::Sequence(ec.cors_origins.iter().map(|o| Value::from(o.as_str())).collect()),
    );
    cors.insert("allow-private-network".into(), true.into());
    config.insert("external-controller-cors".into(), cors.into());
    if ec.external_ui {
        config.insert("external-ui".into(), "ui".into());
        if !ec.external_ui_url.is_empty() {
            config.insert("external-ui-url".into(), ec.external_ui_url.clone().into());
        }
    }
}

/// 第 5 步：hysteria 节点的 `alpn` 写成了逗号分隔的字符串时转成数组
fn split_hysteria_alpn(config: &mut Mapping) {
    let Some(Value::Sequence(proxies)) = config.get_mut("proxies") else { return };
    for proxy in proxies.iter_mut().filter_map(Value::as_mapping_mut) {
        if !matches!(yaml::str_of(proxy, "type"), Some("hysteria" | "hysteria2")) {
            continue;
        }
        if let Some(Value::String(alpn)) = proxy.get("alpn") {
            let list = alpn.split(',').map(str::trim).filter(|s| !s.is_empty()).map(Value::from).collect();
            proxy.insert("alpn".into(), Value::Sequence(list));
        }
    }
}

/// 第 6 步
fn use_tun(config: &mut Mapping, enable: bool) {
    let tun = yaml::mapping_mut(config, "tun");
    tun.insert("enable".into(), enable.into());
    if !enable {
        return;
    }
    // 兼容旧版 clash-base.yaml 与未指定 dns-mode 的订阅：
    // mihomo 在 macOS 上 dns-mode 留空时不会向系统注册 TUN DNS，导致本地 DNS 绕过 TUN 造成污染或规则失效
    if tun.get("dns-mode").is_none_or(yaml::is_blank) {
        tun.insert("dns-mode".into(), "hijack".into());
    }
    let ipv6 = dns_ipv6(config);
    let dns = yaml::mapping_mut(config, "dns");
    let mode = dns.get("enhanced-mode").filter(|v| !v.is_null());
    if mode.is_some_and(|m| m.as_str() != Some("fake-ip")) {
        return;
    }
    dns.insert("enable".into(), true.into());
    fill(dns, "enhanced-mode", "fake-ip");
    fill(dns, "fake-ip-range", "198.18.0.1/16");
    if ipv6 {
        fill(dns, "fake-ip-range6", FAKE_IP_RANGE6);
    }
}

const FAKE_IP_RANGE6: &str = "2001:2::0/64";

/// `dns.ipv6`，没有时看顶层的 `ipv6`，默认开启
fn dns_ipv6(config: &Mapping) -> bool {
    let dns = config.get("dns").and_then(Value::as_mapping);
    dns.and_then(|d| d.get("ipv6")).or_else(|| config.get("ipv6")).and_then(Value::as_bool).unwrap_or(true)
}

/// 键不存在或为 null 时写入，返回是否写入
fn fill(map: &mut Mapping, key: &str, value: &str) -> bool {
    if map.get(key).is_none_or(Value::is_null) {
        map.insert(key.into(), value.into());
        true
    } else {
        false
    }
}

/// 第 7 步：`dns` 浅合并，`hosts` 整体替换。返回写入的路径。
fn apply_dns_override(config: &mut Mapping, dns: &DnsConfig) -> Vec<Vec<String>> {
    let mut paths = Vec::new();
    let target = yaml::mapping_mut(config, "dns");
    for (key, value) in &dns.dns {
        target.insert(key.clone(), value.clone());
        if let Some(key) = key.as_str() {
            paths.push(vec!["dns".to_owned(), key.to_owned()]);
        }
    }
    let ipv6 = dns_ipv6(config);
    let target = yaml::mapping_mut(config, "dns");
    if ipv6
        && yaml::str_of(target, "enhanced-mode") == Some("fake-ip")
        && fill(target, "fake-ip-range6", FAKE_IP_RANGE6)
    {
        paths.push(vec!["dns".to_owned(), "fake-ip-range6".to_owned()]);
    }
    config.insert("hosts".into(), dns.hosts.clone().into());
    paths.push(vec!["hosts".to_owned()]);
    paths
}

/// 链式代理（入口 → … → 出口）：为除入口外的每个节点写入 `dialer-proxy: 上一跳`。
/// 只修改链中的节点，绝不动用户自定义或脚本写入的其他节点的 `dialer-proxy`。
fn apply_proxy_chain(config: &mut Mapping, proxy_chain: &[String], warnings: &mut Vec<String>) {
    let chain = crate::profile::normalize_proxy_chain(proxy_chain.iter().cloned());
    if chain.len() < 2 {
        return;
    }
    let Some(Value::Sequence(proxies)) = config.get_mut("proxies") else {
        warnings.push("proxy chain: no `proxies` list found in config".into());
        return;
    };
    for pair in chain.windows(2) {
        let (prev, curr) = (&pair[0], &pair[1]);
        let found = proxies.iter_mut().filter_map(Value::as_mapping_mut).find(|proxy| {
            proxy.get("name").and_then(|v| match v {
                Value::String(s) => Some(s.as_str() == curr),
                Value::Number(n) => Some(n.to_string() == *curr),
                Value::Bool(b) => Some(b.to_string() == *curr),
                _ => None,
            }) == Some(true)
        });
        match found {
            Some(proxy) => {
                proxy.insert("dialer-proxy".into(), Value::from(prev.as_str()));
            }
            None => {
                warnings.push(format!(
                    "proxy chain: node `{curr}` was not found in `proxies`, skipped `dialer-proxy: {prev}`"
                ));
            }
        }
    }
}

/// 集合代理：根据用户勾选的节点与切换方式自动生成 `PROXY_POOL_GROUP` 代理组，
/// 并将其插入相关 `select` 组的 `proxies` 头部，方便规则/全局模式立即切换使用。
fn apply_proxy_pool(config: &mut Mapping, proxy_pool: &ProxyPool, test_url: &str, warnings: &mut Vec<String>) {
    let pool = proxy_pool.clone().normalized();
    if !pool.is_active() {
        return;
    }

    let mut group = Mapping::new();
    group.insert("name".into(), Value::from(PROXY_POOL_GROUP));
    group.insert("type".into(), Value::from(pool.mode.as_str()));
    group.insert("proxies".into(), Value::Sequence(pool.nodes.iter().map(|n| Value::from(n.as_str())).collect()));
    let url = if test_url.trim().is_empty() { "https://cp.cloudflare.com/generate_204" } else { test_url.trim() };
    group.insert("url".into(), Value::from(url));
    group.insert("interval".into(), Value::from(300u64));
    match pool.mode {
        ProxyPoolMode::LoadBalance => {
            group.insert("strategy".into(), Value::from(pool.strategy.as_str()));
        }
        ProxyPoolMode::UrlTest => {
            group.insert("tolerance".into(), Value::from(50u64));
        }
        ProxyPoolMode::Fallback => {}
    }

    if !matches!(config.get("proxy-groups"), Some(Value::Sequence(_))) {
        config.insert("proxy-groups".into(), Value::Sequence(Vec::new()));
    }
    let Some(Value::Sequence(groups)) = config.get_mut("proxy-groups") else {
        warnings.push("proxy pool: cannot access `proxy-groups`".into());
        return;
    };

    // 如果已存在同名组，先移除再重新生成
    groups.retain(|g| yaml::name_of(g) != Some(PROXY_POOL_GROUP));

    // 将集合代理注入到包含其成员节点的 `select` 组；若无匹配则注入到第一个 `select` 组
    let mut matched_any = false;
    let mut first_select: Option<usize> = None;
    for (ix, item) in groups.iter_mut().enumerate() {
        let Some(m) = item.as_mapping_mut() else { continue };
        if yaml::str_of(m, "type") != Some("select") {
            continue;
        }
        if first_select.is_none() {
            first_select = Some(ix);
        }
        let has_member = m
            .get("proxies")
            .and_then(Value::as_sequence)
            .is_some_and(|list| list.iter().filter_map(Value::as_str).any(|name| pool.nodes.iter().any(|n| n == name)));
        if has_member {
            prepend_group_member(m, PROXY_POOL_GROUP);
            matched_any = true;
        }
    }
    if !matched_any
        && let Some(ix) = first_select
        && let Some(m) = groups[ix].as_mapping_mut()
    {
        prepend_group_member(m, PROXY_POOL_GROUP);
    }

    groups.insert(0, Value::Mapping(group));
}

fn prepend_group_member(group: &mut Mapping, name: &str) {
    match group.get_mut("proxies") {
        Some(Value::Sequence(list)) => {
            if !list.iter().any(|v| v.as_str() == Some(name)) {
                list.insert(0, Value::from(name));
            }
        }
        _ => {
            group.insert("proxies".into(), Value::Sequence(vec![Value::from(name)]));
        }
    }
}

/// 脚本新增或修改了的顶层键
fn changed_keys(before: &Mapping, after: &Mapping) -> Vec<String> {
    after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .filter_map(|(k, _)| k.as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    fn settings() -> AppSettings {
        AppSettings::default()
    }

    fn input<'a>(
        profile: &str,
        base: &'a Mapping,
        settings: &'a AppSettings,
        dns: &'a DnsConfig,
        controller: &'a LocalController,
    ) -> EnhanceInput<'a> {
        EnhanceInput {
            profile: Some(LoadedProfile {
                uid: "R1".into(),
                name: "Demo".into(),
                config: parse_mapping(profile).unwrap(),
            }),
            chain: ProfileChain::default(),
            global: GlobalChain::default(),
            base,
            settings,
            dns,
            controller,
            script_limits: ScriptLimits::default(),
        }
    }

    fn item(uid: &str, text: &str) -> Option<ChainItem> {
        Some(ChainItem { uid: uid.into(), text: text.into() })
    }

    #[test]
    fn controller_fields() {
        let base = parse_mapping("mixed-port: 7897\nsecret: leaked\nexternal-controller: 0.0.0.0:9090").unwrap();
        let dns = DnsConfig::default();
        let controller = LocalController::Pipe(r"\\.\pipe\cg".into());
        let mut s = settings();
        let out = enhance(input("secret: x\nexternal-ui: /tmp", &base, &s, &dns, &controller));
        assert_eq!(out.config.get("external-controller"), Some(&Value::from("")));
        assert_eq!(out.config.get("external-controller-pipe"), Some(&Value::from(r"\\.\pipe\cg")));
        assert!(!out.config.contains_key("secret"));
        assert!(!out.config.contains_key("external-ui"));

        s.core.external_controller.enable = true;
        s.core.external_controller.secret = "s3".into();
        let out = enhance(input("", &base, &s, &dns, &controller));
        assert_eq!(out.config.get("external-controller"), Some(&Value::from("127.0.0.1:9097")));
        assert_eq!(out.config.get("secret"), Some(&Value::from("s3")));
        assert!(out.config.contains_key("external-controller-cors"));
    }

    #[test]
    fn dns_override_states() {
        let base = Mapping::new();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let risky = "dns: { nameserver-policy: { 'geosite:cn': 223.5.5.5 } }";

        let s = settings();
        let out = enhance(input(risky, &base, &s, &dns, &controller));
        assert_eq!(out.dns_override, DnsOverrideState::Disabled);
        assert!(out.config["dns"].get("nameserver-policy").is_some(), "not overridden");

        let mut s = settings();
        s.dns.enable_override = true;
        let out = enhance(input("dns: { enable: true }", &base, &s, &dns, &controller));
        assert_eq!(out.dns_override, DnsOverrideState::Applied);

        let out = enhance(input(risky, &base, &s, &dns, &controller));
        assert_eq!(out.dns_override, DnsOverrideState::Applied);
        assert_eq!(out.config["dns"]["enhanced-mode"], Value::from("fake-ip"));
    }

    #[test]
    fn authoritative_fields_survive_merge_and_script() {
        let base = parse_mapping("mixed-port: 7897\nmode: rule\ntun: { stack: gvisor, device: '' }").unwrap();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let s = settings();
        let mut inp = input("proxies: []", &base, &s, &dns, &controller);
        inp.global.merge = item("Merge", "MODE: global\ntun: { stack: system, device: utun9 }\nmixed-port: 1");
        inp.chain.script = item(
            "s1",
            "function main(c) { c.secret = 'x'; c['log-level'] = 'debug'; c.tun.enable = true; c.extra = 1; return c; }",
        );
        let out = enhance(inp);
        assert_eq!(out.config["mode"], Value::from("rule"));
        assert_eq!(out.config["mixed-port"], Value::from(7897));
        assert_eq!(out.config["tun"]["stack"], Value::from("gvisor"));
        // 基础配置里留空的子键可以由增强项修改
        assert_eq!(out.config["tun"]["device"], Value::from("utun9"));
        assert_eq!(out.config["tun"]["enable"], Value::from(false));
        assert!(!out.config.contains_key("secret"));
        assert_eq!(out.config["extra"], Value::from(1));
        assert_eq!(out.discarded_keys, ["secret", "mixed-port", "mode", "log-level", "tun.enable", "tun.stack"]);

        let merge_logs: Vec<_> = out.chain_logs[&Uid::from("Merge")].iter().map(|l| l.message.as_str()).collect();
        assert_eq!(
            merge_logs,
            [
                "ignored change to `mixed-port`: controlled by app settings",
                "ignored change to `mode`: controlled by app settings",
                "ignored change to `tun.stack`: controlled by app settings",
            ]
        );
        assert_eq!(out.chain_logs[&Uid::from("s1")].len(), 3);
        let keys: Vec<_> = out.exists_keys.iter().map(String::as_str).collect();
        // secret 和 log-level 被恢复为不存在
        assert_eq!(keys, ["extra", "mixed-port", "mode", "proxies", "tun"]);
    }

    #[test]
    fn failing_items_are_skipped() {
        let base = Mapping::new();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let s = settings();
        let mut inp = input("a: 1", &base, &s, &dns, &controller);
        inp.chain.merge = item("m1", "a: [");
        inp.chain.script = item("s1", "function main(c) { console.log('hi'); c.a = 2; throw new Error('x'); }");
        inp.chain.rules = item("r1", "prepend: oops");
        let out = enhance(inp);
        assert_eq!(out.config["a"], Value::from(1));
        for uid in ["m1", "s1", "r1"] {
            let logs = &out.chain_logs[&Uid::from(uid)];
            assert_eq!(logs.last().unwrap().level, ChainLogLevel::Error, "{uid}: {logs:?}");
        }
        assert_eq!(out.chain_logs[&Uid::from("s1")][0].message, "hi");
    }

    #[test]
    fn tun_fills_fake_ip() {
        let base = parse_mapping("ipv6: false").unwrap();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let mut s = settings();
        s.tun.enable = true;
        let out = enhance(input("dns: { nameserver: [1.1.1.1] }", &base, &s, &dns, &controller));
        assert_eq!(out.config["tun"]["dns-mode"], Value::from("hijack"));
        let d = out.config["dns"].as_mapping().unwrap();
        assert_eq!(d["enable"], Value::from(true));
        assert_eq!(d["fake-ip-range"], Value::from("198.18.0.1/16"));
        assert!(!d.contains_key("fake-ip-range6"));

        let out = enhance(input(
            "tun: { dns-mode: native }\ndns: { enhanced-mode: redir-host }",
            &base,
            &s,
            &dns,
            &controller,
        ));
        assert_eq!(out.config["tun"]["dns-mode"], Value::from("native"));
        assert!(!out.config["dns"].as_mapping().unwrap().contains_key("enable"));
    }

    #[test]
    fn proxy_chain_sets_dialer_proxy_without_touching_others() {
        let base = Mapping::new();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let s = settings();
        let profile = r#"
proxies:
  - { name: entry, type: ss, server: 1.1.1.1, port: 443 }
  - { name: mid, type: vless, server: 2.2.2.2, port: 443 }
  - { name: exit, type: socks5, server: 3.3.3.3, port: 1080 }
  - { name: custom, type: http, server: 4.4.4.4, port: 8080, dialer-proxy: entry }
"#;
        let mut inp = input(profile, &base, &s, &dns, &controller);
        inp.chain.proxy_chain = vec!["entry".into(), "mid".into(), "exit".into()];
        let out = enhance(inp);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let proxies = out.config["proxies"].as_sequence().unwrap();
        let dialer = |name: &str| {
            proxies
                .iter()
                .find(|p| yaml::name_of(p) == Some(name))
                .and_then(|p| p.as_mapping())
                .and_then(|m| yaml::str_of(m, "dialer-proxy"))
                .map(str::to_owned)
        };
        assert_eq!(dialer("entry"), None);
        assert_eq!(dialer("mid").as_deref(), Some("entry"));
        assert_eq!(dialer("exit").as_deref(), Some("mid"));
        assert_eq!(dialer("custom").as_deref(), Some("entry"), "user dialer-proxy is kept");

        // 清除链式代理后，用户原有的 dialer-proxy 保持不变
        let out_empty = enhance(input(profile, &base, &s, &dns, &controller));
        let proxies = out_empty.config["proxies"].as_sequence().unwrap();
        let custom = proxies.iter().find(|p| yaml::name_of(p) == Some("custom")).unwrap();
        assert_eq!(yaml::str_of(custom.as_mapping().unwrap(), "dialer-proxy"), Some("entry"));

        // 缺失节点只报警告，不影响生成
        let mut inp_missing = input(profile, &base, &s, &dns, &controller);
        inp_missing.chain.proxy_chain = vec!["entry".into(), "gone".into()];
        let out_missing = enhance(inp_missing);
        assert_eq!(out_missing.warnings.len(), 1);
        assert!(out_missing.warnings[0].contains("gone"));
    }

    #[test]
    fn proxy_pool_creates_group_and_injects_into_select_groups() {
        use crate::profile::{LoadBalanceStrategy, PROXY_POOL_GROUP, ProxyPool, ProxyPoolMode};

        let base = Mapping::new();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let s = settings();
        let profile = r#"
proxies:
  - { name: hk1, type: ss, server: 1.1.1.1, port: 443 }
  - { name: sg1, type: vless, server: 2.2.2.2, port: 443 }
  - { name: jp1, type: trojan, server: 3.3.3.3, port: 443 }
proxy-groups:
  - { name: Proxy, type: select, proxies: [hk1, sg1, jp1] }
  - { name: AdBlock, type: select, proxies: [REJECT, DIRECT] }
"#;
        let mut inp = input(profile, &base, &s, &dns, &controller);
        inp.chain.proxy_pool = ProxyPool {
            mode: ProxyPoolMode::LoadBalance,
            strategy: LoadBalanceStrategy::RoundRobin,
            nodes: vec!["hk1".into(), "sg1".into()],
        };
        let out = enhance(inp);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let groups = out.config["proxy-groups"].as_sequence().unwrap();
        let pool = groups[0].as_mapping().unwrap();
        assert_eq!(yaml::str_of(pool, "name"), Some(PROXY_POOL_GROUP));
        assert_eq!(yaml::str_of(pool, "type"), Some("load-balance"));
        assert_eq!(yaml::str_of(pool, "strategy"), Some("round-robin"));
        assert_eq!(pool["proxies"].as_sequence().unwrap(), &vec![Value::from("hk1"), Value::from("sg1")]);
        // Proxy 组包含成员节点，自动前置集合代理；AdBlock 不含成员节点，不被污染
        let proxy_group = groups.iter().find(|g| yaml::name_of(g) == Some("Proxy")).unwrap().as_mapping().unwrap();
        assert_eq!(proxy_group["proxies"].as_sequence().unwrap()[0], Value::from(PROXY_POOL_GROUP));
        let adblock = groups.iter().find(|g| yaml::name_of(g) == Some("AdBlock")).unwrap().as_mapping().unwrap();
        assert!(!adblock["proxies"].as_sequence().unwrap().contains(&Value::from(PROXY_POOL_GROUP)));

        // 故障转移模式不写 strategy
        let mut inp_fb = input(profile, &base, &s, &dns, &controller);
        inp_fb.chain.proxy_pool = ProxyPool {
            mode: ProxyPoolMode::Fallback,
            strategy: LoadBalanceStrategy::RoundRobin,
            nodes: vec!["sg1".into(), "jp1".into()],
        };
        let out_fb = enhance(inp_fb);
        let pool_fb = out_fb.config["proxy-groups"].as_sequence().unwrap()[0].as_mapping().unwrap();
        assert_eq!(yaml::str_of(pool_fb, "type"), Some("fallback"));
        assert!(!pool_fb.contains_key("strategy"));
    }
}
