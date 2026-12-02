//! 规范化：补默认值、清理失效引用、排列顶层键（docs/04-config.md §6.2 第 12 步）。

use std::collections::HashSet;

use serde_yaml_ng::{Mapping, Value};

use crate::yaml;

/// mihomo 内置的出站，代理组可以直接引用
const BUILTIN_OUTBOUNDS: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE"];

/// 排在前面的顶层键，`*` 结尾表示前缀匹配
const HEAD_KEYS: &[&str] = &[
    "mixed-port",
    "port",
    "socks-port",
    "redir-port",
    "tproxy-port",
    "allow-lan",
    "bind-address",
    "mode",
    "log-level",
    "ipv6",
    "unified-delay",
    "tcp-concurrent",
    "find-process-mode",
    "keep-alive-interval",
    "interface-name",
    "external-controller",
    "external-controller*",
    "secret",
    "external-ui",
    "external-ui*",
    "profile",
    "geodata-mode",
    "geox-url",
    "geo-auto-update",
    "geo-update-interval",
    "tun",
    "dns",
    "hosts",
    "sniffer",
];

/// 排在最后的顶层键，其余的键保持原有顺序放在中间
const TAIL_KEYS: &[&str] = &["proxies", "proxy-providers", "proxy-groups", "rule-providers", "sub-rules", "rules"];

const LOOPBACK: &[&str] = &["127.0.0.1", "localhost", "::1", "[::1]"];

pub(super) fn normalize(config: &mut Mapping, warnings: &mut Vec<String>) {
    if let Some(Value::Mapping(tun)) = config.get_mut("tun")
        && tun.get("mtu").is_none_or(Value::is_null)
    {
        tun.insert("mtu".into(), 1500.into());
    }

    let allow_lan = config.get("allow-lan").and_then(Value::as_bool) == Some(true);
    if allow_lan && yaml::str_of(config, "bind-address").is_some_and(|a| LOOPBACK.contains(&a)) {
        config.insert("bind-address".into(), "*".into());
        warnings.push("`bind-address` was a loopback address while `allow-lan` is on; changed to `*`".into());
    }

    clean_groups(config, warnings);
    sort_keys(config);
}

/// 名字可能被 YAML 解析成数字
fn scalar_name(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn names_in(config: &Mapping, key: &str) -> impl Iterator<Item = String> {
    config
        .get(key)
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_mapping()?.get("name").and_then(scalar_name))
}

/// 去掉代理组中引用了不存在的节点、组或 provider 的项。清理后没有任何成员的组补上 DIRECT。
fn clean_groups(config: &mut Mapping, warnings: &mut Vec<String>) {
    let mut known: HashSet<String> = BUILTIN_OUTBOUNDS.iter().map(|s| (*s).to_owned()).collect();
    known.extend(names_in(config, "proxies"));
    known.extend(names_in(config, "proxy-groups"));
    let providers: HashSet<String> = config
        .get("proxy-providers")
        .and_then(Value::as_mapping)
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| scalar_name(k))
        .collect();

    let Some(Value::Sequence(groups)) = config.get_mut("proxy-groups") else { return };
    for group in groups.iter_mut().filter_map(Value::as_mapping_mut) {
        let name = group.get("name").and_then(scalar_name).unwrap_or_default();
        let mut removed = Vec::new();
        for (key, valid) in [("proxies", &known), ("use", &providers)] {
            if let Some(Value::Sequence(list)) = group.get_mut(key) {
                list.retain(|item| match scalar_name(item) {
                    Some(n) if valid.contains(&n) => true,
                    other => {
                        removed.push(other.unwrap_or_else(|| format!("<{}>", yaml::kind(item))));
                        false
                    }
                });
            }
        }
        if !removed.is_empty() {
            warnings.push(format!("proxy group `{name}`: removed unknown members {}", summarize(&removed)));
        }

        let non_empty = |key: &str| group.get(key).and_then(Value::as_sequence).is_some_and(|s| !s.is_empty());
        let include_all = ["include-all", "include-all-proxies", "include-all-providers"]
            .iter()
            .any(|k| group.get(*k).and_then(Value::as_bool) == Some(true));
        if !non_empty("proxies") && !non_empty("use") && !include_all {
            group.insert("proxies".into(), Value::Sequence(vec!["DIRECT".into()]));
            warnings.push(format!("proxy group `{name}` has no members; added DIRECT"));
        }
    }
}

fn summarize(names: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut out = names.iter().take(SHOWN).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    if names.len() > SHOWN {
        out.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    out
}

fn rank(key: &Value) -> (u8, usize) {
    let Some(key) = key.as_str() else { return (1, 0) };
    let head = HEAD_KEYS.iter().position(|p| match p.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => *p == key,
    });
    if let Some(i) = head {
        return (0, i);
    }
    match TAIL_KEYS.iter().position(|k| *k == key) {
        Some(i) => (2, i),
        None => (1, 0),
    }
}

fn sort_keys(config: &mut Mapping) {
    let mut entries: Vec<(Value, Value)> = std::mem::take(config).into_iter().collect();
    entries.sort_by_key(|(k, _)| rank(k));
    *config = entries.into_iter().collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    #[test]
    fn defaults_and_bind_address() {
        let mut config = parse_mapping("tun: { enable: true }\nallow-lan: true\nbind-address: 127.0.0.1").unwrap();
        let mut warnings = Vec::new();
        normalize(&mut config, &mut warnings);
        assert_eq!(config["tun"]["mtu"], Value::from(1500));
        assert_eq!(config["bind-address"], Value::from("*"));
        assert_eq!(warnings.len(), 1);

        let mut config = parse_mapping("tun: { mtu: 9000 }\nallow-lan: false\nbind-address: 127.0.0.1").unwrap();
        normalize(&mut config, &mut warnings);
        assert_eq!(config["tun"]["mtu"], Value::from(9000));
        assert_eq!(config["bind-address"], Value::from("127.0.0.1"));
    }

    #[test]
    fn group_cleanup() {
        let mut config = parse_mapping(
            "proxies: [{name: a}, {name: 1}]\n\
             proxy-providers: { p1: {} }\n\
             proxy-groups:\n\
             - {name: g1, type: select, proxies: [a, 1, gone, g2, REJECT, [x]], use: [p1, p2]}\n\
             - {name: g2, type: select, proxies: [gone]}\n\
             - {name: g3, type: select, include-all: true}\n\
             - {name: g4, type: select, use: [p1]}",
        )
        .unwrap();
        let mut warnings = Vec::new();
        clean_groups(&mut config, &mut warnings);
        let expected = parse_mapping(
            "proxies: [{name: a}, {name: 1}]\n\
             proxy-providers: { p1: {} }\n\
             proxy-groups:\n\
             - {name: g1, type: select, proxies: [a, 1, g2, REJECT], use: [p1]}\n\
             - {name: g2, type: select, proxies: [DIRECT]}\n\
             - {name: g3, type: select, include-all: true}\n\
             - {name: g4, type: select, use: [p1]}",
        )
        .unwrap();
        assert_eq!(config, expected);
        assert_eq!(
            warnings,
            [
                "proxy group `g1`: removed unknown members `gone`, `<sequence>`, `p2`",
                "proxy group `g2`: removed unknown members `gone`",
                "proxy group `g2` has no members; added DIRECT",
            ]
        );
    }

    #[test]
    fn key_order() {
        let mut config = parse_mapping(
            "rules: []\nproxies: []\ncustom-b: 1\ndns: {}\nexternal-controller-unix: x\nmode: rule\n\
             custom-a: 2\nexternal-controller: ''\nproxy-groups: []\nmixed-port: 1",
        )
        .unwrap();
        sort_keys(&mut config);
        let keys: Vec<_> = config.keys().filter_map(Value::as_str).collect();
        assert_eq!(
            keys,
            [
                "mixed-port",
                "mode",
                "external-controller",
                "external-controller-unix",
                "dns",
                "custom-b",
                "custom-a",
                "proxies",
                "proxy-groups",
                "rules"
            ]
        );
    }
}
