//! clash-base.yaml：用户可修改的 mihomo 顶层字段，以原始 Mapping 保存（docs/04-config.md §3.2）。

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::effects::Effects;
use crate::store::Persist;

/// 由 `CoreSettings` 推导、每次生成运行时配置时注入的控制器字段。
/// 不从 clash-base.yaml 读取，也不允许订阅提供。
pub const CONTROLLER_KEYS: &[&str] = &[
    "external-controller",
    "external-controller-unix",
    "external-controller-pipe",
    "external-controller-tls",
    "external-controller-cors",
    "secret",
    "external-ui",
    "external-ui-url",
    "external-ui-name",
];

/// 由设置决定、Merge / Script 修改无效的顶层字段（docs/04-config.md §6.2 第 8 步）
pub const CONTROL_PLANE_KEYS: &[&str] = &[
    "external-controller",
    "external-controller-unix",
    "external-controller-pipe",
    "external-controller-tls",
    "external-controller-cors",
    "secret",
    "external-ui",
    "external-ui-url",
    "mixed-port",
    "socks-port",
    "port",
    "redir-port",
    "tproxy-port",
    "mode",
    "allow-lan",
    "log-level",
    "ipv6",
    "unified-delay",
];

/// 只在 Linux 上可用的入站端口
pub const LINUX_ONLY_PORTS: &[&str] = &["redir-port", "tproxy-port"];

const DEFAULT_BASE: &str = r#"
mixed-port: 7897
socks-port: 7898
port: 7899
redir-port: 7895
tproxy-port: 7896
allow-lan: false
mode: rule
log-level: info
ipv6: true
unified-delay: true
tcp-concurrent: true
# 安装包不带 geo 数据，第一次下载后由内核定期更新（docs/02-core.md §10.1）
geo-auto-update: true
geo-update-interval: 24
profile:
  store-selected: true
  store-fake-ip: true
tun:
  stack: mixed
  auto-route: true
  strict-route: false
  auto-detect-interface: true
  dns-mode: hijack
  dns-hijack:
    - any:53
    - tcp://any:53
  mtu: 1500
"#;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClashBase(pub Mapping);

impl Default for ClashBase {
    fn default() -> Self {
        let mut map: Mapping = serde_yaml_ng::from_str(DEFAULT_BASE).expect("built-in clash-base is valid");
        if cfg!(windows) {
            for key in LINUX_ONLY_PORTS {
                map.shift_remove(*key);
            }
        }
        Self(map)
    }
}

impl Persist for ClashBase {
    const VERSION: u32 = 1;

    fn validate(&self) -> Result<(), String> {
        for key in ["mixed-port", "socks-port", "port", "redir-port", "tproxy-port"] {
            match self.0.get(key) {
                None => {}
                Some(v) if v.as_u64().is_some_and(|p| p <= u16::MAX as u64) => {}
                Some(v) => return Err(format!("{key}: invalid port {v:?}")),
            }
        }
        if let Some(v) = self.0.get("tun")
            && !v.is_mapping()
            && !v.is_null()
        {
            return Err("tun must be a mapping".into());
        }
        Ok(())
    }
}

impl ClashBase {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    pub fn port(&self, key: &str) -> Option<u16> {
        self.0.get(key).and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0)
    }

    pub fn mode(&self) -> &str {
        self.0.get("mode").and_then(Value::as_str).unwrap_or("rule")
    }

    /// 端口变化要更新系统代理和托盘，模式变化要更新托盘，其余只需要重新生成配置
    pub fn effects(old: &Self, new: &Self) -> Effects {
        let mut effects = Effects::empty();
        let keys = old.0.keys().chain(new.0.keys());
        for key in keys {
            if old.0.get(key) == new.0.get(key) {
                continue;
            }
            effects |= match key.as_str() {
                Some("mixed-port" | "port") => Effects::RUNTIME_CONFIG | Effects::SYSPROXY | Effects::TRAY,
                Some("mode") => Effects::RUNTIME_CONFIG | Effects::TRAY,
                _ => Effects::RUNTIME_CONFIG,
            };
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_base() {
        let base = ClashBase::default();
        assert_eq!(base.port("mixed-port"), Some(7897));
        assert_eq!(base.mode(), "rule");
        assert_eq!(base.port("redir-port").is_some(), !cfg!(windows));
        assert!(base.validate().is_ok());
        for key in CONTROLLER_KEYS {
            assert!(!base.0.contains_key(*key));
        }
    }

    #[test]
    fn effects() {
        let old = ClashBase::default();
        let mut new = old.clone();
        assert!(ClashBase::effects(&old, &new).is_empty());
        new.0.insert("mode".into(), "global".into());
        assert_eq!(ClashBase::effects(&old, &new), Effects::RUNTIME_CONFIG | Effects::TRAY);
        new.0.insert("mixed-port".into(), 1234.into());
        assert!(ClashBase::effects(&old, &new).contains(Effects::SYSPROXY));
        let mut new = old.clone();
        new.0.shift_remove("tun");
        assert_eq!(ClashBase::effects(&old, &new), Effects::RUNTIME_CONFIG);
    }

    #[test]
    fn validation() {
        let mut base = ClashBase::default();
        base.0.insert("mixed-port".into(), "x".into());
        assert!(base.validate().is_err());
        base.0.insert("mixed-port".into(), 70000.into());
        assert!(base.validate().is_err());
    }
}
