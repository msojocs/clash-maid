//! 由设置决定的“权威字段”：增强项对它们的修改无效（docs/04-config.md §6.2 第 8、11 步）。

use serde_yaml_ng::{Mapping, Value};

use crate::base::CONTROL_PLANE_KEYS;
use crate::yaml::{self, get_path, set_path};

/// 需要保护的路径：控制面字段、`tun.enable`、基础配置中填写了的 `tun.*`，以及 DNS 覆写写入的字段
pub(super) fn paths(base: &Mapping, dns_paths: Vec<Vec<String>>) -> Vec<Vec<String>> {
    let mut paths: Vec<Vec<String>> = CONTROL_PLANE_KEYS.iter().map(|k| vec![(*k).to_owned()]).collect();
    paths.push(vec!["tun".to_owned(), "enable".to_owned()]);
    for (key, value) in base.get("tun").and_then(Value::as_mapping).into_iter().flatten() {
        if let Some(key) = key.as_str()
            && key != "enable"
            && !yaml::is_blank(value)
        {
            paths.push(vec!["tun".to_owned(), key.to_owned()]);
        }
    }
    paths.extend(dns_paths);
    paths
}

pub(super) struct Authority {
    entries: Vec<(Vec<String>, Option<Value>)>,
}

impl Authority {
    pub(super) fn capture(config: &Mapping, mut paths: Vec<Vec<String>>) -> Self {
        let mut seen = std::collections::HashSet::new();
        paths.retain(|p| seen.insert(p.clone()));
        let entries = paths.into_iter().map(|p| {
            let value = get_path(config, &p).cloned();
            (p, value)
        });
        Self { entries: entries.collect() }
    }

    /// 当前各字段的值，与 [`Self::changed`] 配合找出某一步改了哪些字段
    pub(super) fn read(&self, config: &Mapping) -> Vec<Option<Value>> {
        self.entries.iter().map(|(p, _)| get_path(config, p).cloned()).collect()
    }

    pub(super) fn changed(&self, before: &[Option<Value>], config: &Mapping) -> Vec<String> {
        self.entries
            .iter()
            .zip(before)
            .filter(|((p, _), old)| get_path(config, p) != old.as_ref())
            .map(|((p, _), _)| p.join("."))
            .collect()
    }

    /// 写回快照，返回被改回的字段
    pub(super) fn enforce(&self, config: &mut Mapping) -> Vec<String> {
        let mut discarded = Vec::new();
        for (path, value) in &self.entries {
            if get_path(config, path) != value.as_ref() {
                set_path(config, path, value.clone());
                discarded.push(path.join("."));
            }
        }
        discarded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    #[test]
    fn capture_and_enforce() {
        let base = parse_mapping("tun: { stack: mixed, device: '', mtu: null }").unwrap();
        let p = paths(&base, vec![vec!["hosts".into()]]);
        assert!(p.contains(&vec!["tun".into(), "stack".into()]));
        assert!(!p.contains(&vec!["tun".into(), "device".into()]));

        let mut config = parse_mapping("mode: rule\ntun: { enable: false, stack: mixed }").unwrap();
        let authority = Authority::capture(&config, p);
        let before = authority.read(&config);
        config.insert("mode".into(), "global".into());
        config.insert("secret".into(), "x".into());
        config.insert("tun".into(), 1.into());
        config.insert("hosts".into(), Mapping::new().into());
        assert_eq!(authority.changed(&before, &config), ["secret", "mode", "tun.enable", "tun.stack", "hosts"]);
        assert_eq!(authority.enforce(&mut config), ["secret", "mode", "tun.enable", "tun.stack", "hosts"]);
        assert_eq!(config, parse_mapping("mode: rule\ntun: { enable: false, stack: mixed }").unwrap());
    }
}
