//! dns.yaml 与按订阅确认的 DNS 覆写（docs/04-config.md §7）。

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};

use crate::store::Persist;

/// 订阅中出现这些 `dns` 子键时，覆写可能破坏订阅，需要用户确认
pub const RISKY_DNS_KEYS: &[&str] = &["nameserver-policy", "proxy-server-nameserver", "proxy-server-nameserver-policy"];

const DEFAULT_DNS: &str = r#"
dns:
  enable: true
  ipv6: true
  enhanced-mode: fake-ip
  fake-ip-range: 198.18.0.1/16
  fake-ip-filter:
    - "*.lan"
    - "*.local"
    - "+.home.arpa"
    - time.*.com
    - ntp.*.com
  default-nameserver:
    - 223.5.5.5
    - 1.1.1.1
  nameserver:
    - https://dns.alidns.com/dns-query
    - https://cloudflare-dns.com/dns-query
hosts: {}
"#;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DnsConfig {
    /// mihomo 的 `dns` 配置，浅合并到运行时配置上
    pub dns: Mapping,
    /// 整体替换运行时配置的 `hosts`
    pub hosts: Mapping,
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl Default for DnsConfig {
    fn default() -> Self {
        // 不能直接反序列化成 DnsConfig：容器级 `#[serde(default)]` 会先调用 default()，导致无限递归
        let mut map: Mapping = serde_yaml_ng::from_str(DEFAULT_DNS).expect("built-in dns.yaml is valid");
        let mut take = |key: &str| match map.shift_remove(key) {
            Some(Value::Mapping(m)) => m,
            _ => Mapping::new(),
        };
        Self { dns: take("dns"), hosts: take("hosts"), unknown: Mapping::new() }
    }
}

impl Persist for DnsConfig {
    const VERSION: u32 = 1;
}

/// 订阅的 DNS 风险指纹。订阅没有任何风险字段时返回 `None`，此时覆写不需要确认。
///
/// `sha256(uid ‖ 0x00 ‖ 规范化 JSON)`，规范化 JSON 是由这三个字段组成的对象（缺失的为 null），键按字典序排列。
pub fn fingerprint(uid: &str, profile: &Mapping) -> Option<String> {
    let dns = profile.get("dns").and_then(Value::as_mapping);
    let fields: Vec<(&str, Option<&Value>)> =
        RISKY_DNS_KEYS.iter().map(|key| (*key, dns.and_then(|d| d.get(*key)))).collect();
    if fields.iter().all(|(_, v)| v.is_none_or(Value::is_null)) {
        return None;
    }
    let mut canonical = String::from("{");
    let mut sorted = fields;
    sorted.sort_by_key(|(k, _)| *k);
    for (i, (key, value)) in sorted.into_iter().enumerate() {
        if i > 0 {
            canonical.push(',');
        }
        write_json_string(&mut canonical, key);
        canonical.push(':');
        write_canonical(&mut canonical, value.unwrap_or(&Value::Null));
    }
    canonical.push('}');

    let mut hasher = Sha256::new();
    hasher.update(uid.as_bytes());
    hasher.update([0u8]);
    hasher.update(canonical.as_bytes());
    Some(hex::encode(hasher.finalize()))
}

fn write_json_string(out: &mut String, s: &str) {
    out.push_str(&serde_json::Value::String(s.to_owned()).to_string());
}

/// 键排序、无空白的 JSON。非字符串的键转成字符串。
fn write_canonical(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => write_json_string(out, s),
        Value::Sequence(seq) => {
            out.push('[');
            for (i, item) in seq.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(out, item);
            }
            out.push(']');
        }
        Value::Mapping(map) => {
            let mut entries: Vec<(String, &Value)> = map.iter().map(|(k, v)| (key_string(k), v)).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(out, &k);
                out.push(':');
                write_canonical(out, v);
            }
            out.push('}');
        }
        Value::Tagged(tagged) => write_canonical(out, &tagged.value),
    }
}

fn key_string(key: &Value) -> String {
    match key {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        other => serde_yaml_ng::to_string(other).unwrap_or_default().trim_end().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    #[test]
    fn default_parses() {
        let dns = DnsConfig::default();
        assert_eq!(dns.dns.get("enhanced-mode").and_then(Value::as_str), Some("fake-ip"));
        assert!(dns.hosts.is_empty());
    }

    #[test]
    fn fingerprint_is_stable_and_order_independent() {
        let plain = parse_mapping("dns: { enable: true, nameserver: [1.1.1.1] }").unwrap();
        assert_eq!(fingerprint("R1", &plain), None);
        assert_eq!(fingerprint("R1", &Mapping::new()), None);

        let a = parse_mapping(
            "dns:\n  nameserver-policy:\n    geosite:cn: 223.5.5.5\n    '+.example.com': [1.1.1.1, 8.8.8.8]\n",
        )
        .unwrap();
        let b = parse_mapping(
            "dns:\n  enable: false\n  nameserver-policy:\n    '+.example.com': [1.1.1.1, 8.8.8.8]\n    geosite:cn: 223.5.5.5\n",
        )
        .unwrap();
        let fa = fingerprint("R1", &a).unwrap();
        assert_eq!(fa.len(), 64);
        assert_eq!(Some(&fa), fingerprint("R1", &b).as_ref(), "key order and unrelated keys do not matter");
        assert_ne!(Some(&fa), fingerprint("R2", &a).as_ref(), "uid is part of the fingerprint");

        let c = parse_mapping("dns:\n  nameserver-policy:\n    geosite:cn: 119.29.29.29\n").unwrap();
        assert_ne!(fingerprint("R1", &a), fingerprint("R1", &c));
    }

    #[test]
    fn canonical_json() {
        let v: Value = serde_yaml_ng::from_str("{b: [1, \"x\\\"y\"], a: {d: null, c: true}, 1: 2.5}").unwrap();
        let mut out = String::new();
        write_canonical(&mut out, &v);
        assert_eq!(out, r#"{"1":2.5,"a":{"c":true,"d":null},"b":[1,"x\"y"]}"#);
    }
}
