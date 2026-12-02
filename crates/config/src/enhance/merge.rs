//! Merge 增强项的合并语义（docs/04-config.md §6.3）。

use serde_yaml_ng::{Mapping, Value};

/// 把 Merge 文件合并到配置上，返回涉及的顶层键（已转成小写）。
///
/// - 顶层键先转成小写；
/// - Mapping 递归合并，序列和标量直接替换；
/// - `dns` 只合并一层，`hosts` 整体替换。
pub fn merge_into(config: &mut Mapping, patch: Mapping) -> Vec<String> {
    let mut keys = Vec::with_capacity(patch.len());
    for (key, value) in patch {
        let key = match key {
            Value::String(s) => Value::String(s.to_lowercase()),
            other => other,
        };
        let name = key.as_str().map(str::to_owned);
        match (name.as_deref(), config.get_mut(&key), value) {
            (Some("hosts"), _, value) | (_, None, value) => {
                config.insert(key, value);
            }
            (Some("dns"), Some(Value::Mapping(target)), Value::Mapping(patch)) => {
                for (k, v) in patch {
                    target.insert(k, v);
                }
            }
            (_, Some(target), value) => deep_merge(target, value),
        }
        keys.extend(name);
    }
    keys
}

fn deep_merge(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Mapping(target), Value::Mapping(patch)) => {
            for (k, v) in patch {
                match target.get_mut(&k) {
                    Some(slot) => deep_merge(slot, v),
                    None => {
                        target.insert(k, v);
                    }
                }
            }
        }
        (target, patch) => *target = patch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    #[test]
    fn semantics() {
        let mut config = parse_mapping(
            "mode: rule\n\
             tun: { enable: false, dns-hijack: [any:53], route: { a: 1, b: 2 } }\n\
             dns: { enable: true, fallback-filter: { geoip: true, ipcidr: [x] } }\n\
             hosts: { a.lan: 10.0.0.1 }\n\
             rules: [r1, r2]",
        )
        .unwrap();
        let patch = parse_mapping(
            "Mode: global\n\
             TUN: { dns-hijack: [tcp://any:53], route: { b: 3 } }\n\
             dns: { fallback-filter: { geoip: false } }\n\
             hosts: { b.lan: 10.0.0.2 }\n\
             rules: [r3]\n\
             sniffer: { enable: true }",
        )
        .unwrap();
        let keys = merge_into(&mut config, patch);
        assert_eq!(keys, ["mode", "tun", "dns", "hosts", "rules", "sniffer"]);
        let expected = parse_mapping(
            "mode: global\n\
             tun: { enable: false, dns-hijack: ['tcp://any:53'], route: { a: 1, b: 3 } }\n\
             dns: { enable: true, fallback-filter: { geoip: false } }\n\
             hosts: { b.lan: 10.0.0.2 }\n\
             rules: [r3]\n\
             sniffer: { enable: true }",
        )
        .unwrap();
        assert_eq!(config, expected);
    }

    #[test]
    fn replaces_mismatched_types() {
        let mut config = parse_mapping("dns: null\ntun: 1\nlist: { a: 1 }").unwrap();
        merge_into(&mut config, parse_mapping("dns: { enable: true }\ntun: { enable: true }\nlist: [1]").unwrap());
        assert_eq!(config, parse_mapping("dns: { enable: true }\ntun: { enable: true }\nlist: [1]").unwrap());
    }
}
