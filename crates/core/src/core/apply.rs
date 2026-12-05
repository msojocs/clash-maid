//! 配置下发策略（docs/02-core.md §6）：比较新旧运行时配置，选择代价最小的方式。

use std::collections::{HashMap, HashSet};

use cm_config::profile::Selected;
use cm_config::yaml;
use cm_mihomo::{Proxy, ProxyKind};
use serde_yaml_ng::{Mapping, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum ApplyPlan {
    Noop,
    /// `PATCH /configs` 的请求体
    Patch(serde_json::Value),
    /// `PUT /configs?force=true`
    Reload,
}

pub(crate) const PORT_KEYS: &[&str] = &["port", "socks-port", "mixed-port", "redir-port", "tproxy-port"];

/// 可以 PATCH 的其他顶层键（mihomo `hub/route/configs.go` 的 `configSchema` 中与配置文件同名的字段）
const PATCH_KEYS: &[&str] =
    &["mode", "log-level", "allow-lan", "bind-address", "ipv6", "tcp-concurrent", "interface-name"];

/// 可以 PATCH 的 `tun` 子键
const TUN_PATCH_KEYS: &[&str] = &[
    "enable",
    "device",
    "stack",
    "dns-mode",
    "dns-hijack",
    "auto-route",
    "auto-detect-interface",
    "mtu",
    "gso",
    "gso-max-size",
    "inet6-address",
    "strict-route",
    "route-address",
    "route-exclude-address",
    "include-interface",
    "exclude-interface",
    "auto-redirect",
];

pub fn plan(old: &Mapping, new: &Mapping) -> ApplyPlan {
    if old == new {
        return ApplyPlan::Noop;
    }
    let mut patch = serde_json::Map::new();
    let mut seen = HashSet::new();
    for key in old.keys().chain(new.keys()) {
        if !seen.insert(key) {
            continue;
        }
        let (before, after) = (old.get(key), new.get(key));
        if before == after {
            continue;
        }
        let Some(name) = key.as_str() else { return ApplyPlan::Reload };
        let value = match (name, after) {
            // 删除端口等于关闭监听
            (name, None) if PORT_KEYS.contains(&name) => Some(serde_json::Value::from(0)),
            (name, Some(v)) if PORT_KEYS.contains(&name) || PATCH_KEYS.contains(&name) => yaml::to_json(v).ok(),
            ("tun", Some(Value::Mapping(tun))) if tun_patchable(before, tun) => tun_json(tun),
            _ => None,
        };
        let Some(value) = value else { return ApplyPlan::Reload };
        patch.insert(name.to_owned(), value);
    }
    ApplyPlan::Patch(serde_json::Value::Object(patch))
}

fn tun_patchable(before: Option<&Value>, after: &Mapping) -> bool {
    let empty = Mapping::new();
    let before = match before {
        None | Some(Value::Null) => &empty,
        Some(Value::Mapping(m)) => m,
        Some(_) => return false,
    };
    before.keys().chain(after.keys()).all(|key| {
        let (b, a) = (before.get(key), after.get(key));
        b == a || (a.is_some() && key.as_str().is_some_and(|k| TUN_PATCH_KEYS.contains(&k)))
    })
}

/// mihomo 的 `tunSchema.Enable` 不是指针，缺省会被当成 false，所以总是带上 `enable`
fn tun_json(tun: &Mapping) -> Option<serde_json::Value> {
    let mut json = yaml::mapping_to_json(tun).ok()?;
    json.entry("enable").or_insert(false.into());
    Some(serde_json::Value::Object(json))
}

/// 启动或重载后需要恢复的选择 `(组, 节点)`：只处理 Selector 组，节点必须仍在组内，且与当前选择不同
pub fn selections_to_restore(proxies: &HashMap<String, Proxy>, selected: &[Selected]) -> Vec<(String, String)> {
    selected
        .iter()
        .filter(|s| {
            proxies.get(&s.name).is_some_and(|group| {
                group.kind == ProxyKind::Selector
                    && group.all.contains(&s.now)
                    && group.now.as_deref() != Some(s.now.as_str())
            })
        })
        .map(|s| (s.name.clone(), s.now.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn map(s: &str) -> Mapping {
        yaml::parse_mapping(s).unwrap()
    }

    #[test]
    fn plans() {
        let base = "mode: rule\nmixed-port: 7897\nsocks-port: 7898\nrules: [MATCH,DIRECT]\n\
                    tun: { enable: false, stack: mixed, auto-route: true }";
        let old = map(base);
        assert_eq!(plan(&old, &old.clone()), ApplyPlan::Noop);

        let mut new = old.clone();
        new.insert("mode".into(), "global".into());
        new.insert("mixed-port".into(), 7000.into());
        new.shift_remove("socks-port");
        assert_eq!(plan(&old, &new), ApplyPlan::Patch(json!({"mode": "global", "mixed-port": 7000, "socks-port": 0})));

        let new = map(&base.replace("enable: false", "enable: true, dns-mode: hijack, mtu: 9000"));
        assert_eq!(
            plan(&old, &new),
            ApplyPlan::Patch(
                json!({"tun": {"enable": true, "dns-mode": "hijack", "stack": "mixed", "auto-route": true, "mtu": 9000}})
            )
        );

        // 删除 tun 子键、修改不在白名单中的子键或顶层键，都需要重载
        assert_eq!(plan(&old, &map(&base.replace(", auto-route: true", ""))), ApplyPlan::Reload);
        assert_eq!(
            plan(&old, &map(&base.replace("auto-route: true", "auto-route: true, table: 3"))),
            ApplyPlan::Reload
        );
        assert_eq!(plan(&old, &map(&base.replace("DIRECT", "REJECT"))), ApplyPlan::Reload);
        let mut new = old.clone();
        new.shift_remove("mode");
        assert_eq!(plan(&old, &new), ApplyPlan::Reload);

        // 原来没有 tun 时也可以 PATCH，并补上 enable
        let mut no_tun = old.clone();
        no_tun.shift_remove("tun");
        let mut new = no_tun.clone();
        new.insert("tun".into(), Value::Mapping(map("stack: gvisor")));
        assert_eq!(plan(&no_tun, &new), ApplyPlan::Patch(json!({"tun": {"stack": "gvisor", "enable": false}})));
    }

    fn proxy(kind: &str, now: &str, all: &[&str]) -> Proxy {
        serde_json::from_value(json!({"name": "g", "type": kind, "now": now, "all": all})).unwrap()
    }

    #[test]
    fn selections() {
        let proxies = HashMap::from([
            ("Select".to_owned(), proxy("Selector", "a", &["a", "b"])),
            ("Auto".to_owned(), proxy("URLTest", "a", &["a", "b"])),
        ]);
        let sel = |name: &str, now: &str| Selected { name: name.into(), now: now.into() };
        let restore = selections_to_restore(
            &proxies,
            &[sel("Select", "b"), sel("Select", "a"), sel("Select", "gone"), sel("Auto", "b"), sel("Missing", "a")],
        );
        assert_eq!(restore, [("Select".to_owned(), "b".to_owned())]);
    }
}
