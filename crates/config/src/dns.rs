//! dns.yaml：DNS 覆写配置（docs/04-config.md §7）。

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::store::Persist;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parses() {
        let dns = DnsConfig::default();
        assert_eq!(dns.dns.get("enhanced-mode").and_then(Value::as_str), Some("fake-ip"));
        assert!(dns.hosts.is_empty());
    }
}
