//! Rules / Proxies / Groups 序列增强：`prepend`、`append`、`delete`（docs/04-config.md §6.2 第 2 步）。

use std::collections::HashSet;

use serde_yaml_ng::{Mapping, Value};

use crate::yaml;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Rules,
    Proxies,
    Groups,
}

impl Target {
    fn key(self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Proxies => "proxies",
            Self::Groups => "proxy-groups",
        }
    }
}

/// 增强项文件的内容，格式与 CVR 相同
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeqPatch {
    pub prepend: Vec<Value>,
    pub append: Vec<Value>,
    pub delete: Vec<Value>,
    /// 其他键，写回时原样保留
    pub extra: Mapping,
}

const KEYS: [&str; 3] = ["prepend", "append", "delete"];

impl SeqPatch {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut map = yaml::parse_mapping(text).map_err(|e| e.to_string())?;
        let mut list = |key: &str| match map.remove(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Sequence(seq)) => Ok(seq),
            Some(other) => Err(format!("`{key}` must be a sequence, found {}", yaml::kind(&other))),
        };
        let [prepend, append, delete] = KEYS.map(&mut list);
        Ok(Self { prepend: prepend?, append: append?, delete: delete?, extra: map })
    }

    /// 可视化编辑器写回文件的内容，三个列表在前
    pub fn to_yaml(&self) -> String {
        let mut map = Mapping::new();
        for (key, list) in KEYS.into_iter().zip([&self.prepend, &self.append, &self.delete]) {
            map.insert(key.into(), Value::Sequence(list.clone()));
        }
        map.extend(self.extra.iter().map(|(k, v)| (k.clone(), v.clone())));
        serde_yaml_ng::to_string(&map).unwrap_or_default()
    }

    fn is_empty(&self) -> bool {
        self.prepend.is_empty() && self.append.is_empty() && self.delete.is_empty()
    }
}

/// 应用到配置上，返回需要告诉用户的警告
pub(super) fn apply(config: &mut Mapping, target: Target, patch: &SeqPatch) -> Vec<String> {
    let mut warnings = Vec::new();
    if patch.is_empty() {
        return warnings;
    }
    let key = target.key();
    let existing = match config.get_mut(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Sequence(seq)) => std::mem::take(seq),
        Some(other) => {
            warnings.push(format!("`{key}` in the profile is a {}, replaced", yaml::kind(other)));
            Vec::new()
        }
    };
    match target {
        Target::Rules => {
            let result = apply_rules(existing, patch, &mut warnings);
            config.insert(key.into(), Value::Sequence(result));
        }
        Target::Proxies | Target::Groups => {
            let (result, removed, added) = apply_named(existing, patch, &mut warnings);
            config.insert(key.into(), Value::Sequence(result));
            remove_references(config, &removed);
            if target == Target::Proxies {
                add_to_first_select(config, &added);
            }
        }
    }
    warnings
}

/// 规则按逗号分隔的各段去掉空白后比较
pub fn rule_key(rule: &Value) -> Option<String> {
    let rule = rule.as_str()?;
    Some(rule.split(',').map(str::trim).collect::<Vec<_>>().join(","))
}

fn apply_rules(existing: Vec<Value>, patch: &SeqPatch, warnings: &mut Vec<String>) -> Vec<Value> {
    let mut deleted = HashSet::new();
    for item in &patch.delete {
        match rule_key(item) {
            Some(key) => {
                deleted.insert(key);
            }
            None => warnings.push(format!("ignored a {} in `delete`, expected a rule string", yaml::kind(item))),
        }
    }
    let kept = existing.into_iter().filter(|rule| rule_key(rule).is_none_or(|k| !deleted.contains(&k)));
    patch.prepend.iter().cloned().chain(kept).chain(patch.append.iter().cloned()).collect()
}

/// 节点和组的名字。`delete` 中可以直接写名字，也可以写整个条目。
pub fn item_name(item: &Value) -> Option<&str> {
    item.as_str().or_else(|| yaml::name_of(item))
}

/// 返回 (结果, 被删掉的名字, 新增的名字)。与原有条目同名的新条目会替换原条目，不算新增也不算删除。
fn apply_named(
    existing: Vec<Value>,
    patch: &SeqPatch,
    warnings: &mut Vec<String>,
) -> (Vec<Value>, HashSet<String>, Vec<String>) {
    let mut deleted = HashSet::new();
    for item in &patch.delete {
        match item_name(item) {
            Some(name) => {
                deleted.insert(name.to_owned());
            }
            None => warnings.push(format!("ignored a {} in `delete`, expected a name", yaml::kind(item))),
        }
    }

    let mut additions = Vec::new();
    let mut prepend = Vec::new();
    let mut append = Vec::new();
    for (source, out, list) in [("prepend", &mut prepend, &patch.prepend), ("append", &mut append, &patch.append)] {
        for item in list {
            match yaml::name_of(item) {
                Some(name) => {
                    additions.push(name.to_owned());
                    out.push(item.clone());
                }
                None => warnings.push(format!("ignored an entry without a `name` in `{source}`")),
            }
        }
    }
    let added_set: HashSet<&str> = additions.iter().map(String::as_str).collect();

    let original: HashSet<String> = existing.iter().filter_map(item_name).map(str::to_owned).collect();
    let kept = existing
        .into_iter()
        .filter(|item| item_name(item).is_none_or(|n| !deleted.contains(n) && !added_set.contains(n)));
    let result = prepend.into_iter().chain(kept).chain(append).collect();

    let removed = deleted.into_iter().filter(|n| !added_set.contains(n.as_str())).collect();
    let mut seen = HashSet::new();
    let added = additions.iter().filter(|n| !original.contains(*n) && seen.insert(n.as_str())).cloned().collect();
    (result, removed, added)
}

fn groups_mut(config: &mut Mapping) -> impl Iterator<Item = &mut Mapping> {
    config
        .get_mut("proxy-groups")
        .and_then(Value::as_sequence_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_mapping_mut)
}

/// 从所有组的 `proxies` 中去掉被删除的节点或组
fn remove_references(config: &mut Mapping, removed: &HashSet<String>) {
    if removed.is_empty() {
        return;
    }
    for group in groups_mut(config) {
        if let Some(Value::Sequence(proxies)) = group.get_mut("proxies") {
            proxies.retain(|p| p.as_str().is_none_or(|n| !removed.contains(n)));
        }
    }
}

/// 新增的节点放到第一个 select 组的开头
fn add_to_first_select(config: &mut Mapping, added: &[String]) {
    if added.is_empty() {
        return;
    }
    let Some(group) = groups_mut(config).find(|g| yaml::str_of(g, "type") == Some("select")) else { return };
    let slot = group.entry("proxies".into()).or_insert(Value::Null);
    if !slot.is_sequence() {
        *slot = Value::Sequence(Vec::new());
    }
    let Value::Sequence(proxies) = slot else { unreachable!() };
    let present: HashSet<&str> = proxies.iter().filter_map(Value::as_str).collect();
    let new: Vec<Value> =
        added.iter().filter(|n| !present.contains(n.as_str())).map(|n| Value::from(n.as_str())).collect();
    proxies.splice(0..0, new);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    fn patch(text: &str) -> SeqPatch {
        SeqPatch::parse(text).unwrap()
    }

    #[test]
    fn parse_errors() {
        assert_eq!(patch("prepend: null\n"), SeqPatch::default());
        assert!(SeqPatch::parse("prepend: x").is_err());
        assert!(SeqPatch::parse("[").is_err());
    }

    #[test]
    fn round_trip_keeps_other_keys() {
        let p = patch("note: keep\ndelete: [a]\nprepend: ['DOMAIN,x.com,DIRECT']\n");
        assert_eq!(p.extra, parse_mapping("note: keep").unwrap());
        let text = p.to_yaml();
        assert_eq!(text, "prepend:\n- DOMAIN,x.com,DIRECT\nappend: []\ndelete:\n- a\nnote: keep\n");
        assert_eq!(patch(&text), p);
    }

    #[test]
    fn rules() {
        let mut config = parse_mapping("rules: ['DOMAIN,a.com,DIRECT', 'GEOIP,CN,DIRECT', 'MATCH,Proxy']").unwrap();
        let w = apply(
            &mut config,
            Target::Rules,
            &patch("prepend: ['DOMAIN,b.com,REJECT']\nappend: [x]\ndelete: [' GEOIP , CN,DIRECT', 1]"),
        );
        assert_eq!(w.len(), 1);
        assert_eq!(
            config,
            parse_mapping("rules: ['DOMAIN,b.com,REJECT', 'DOMAIN,a.com,DIRECT', 'MATCH,Proxy', x]").unwrap()
        );
    }

    #[test]
    fn empty_patch_does_not_create_key() {
        let mut config = Mapping::new();
        apply(&mut config, Target::Rules, &patch("delete: []"));
        assert!(config.is_empty());
        apply(&mut config, Target::Rules, &patch("append: [MATCH,DIRECT]"));
        assert_eq!(config, parse_mapping("rules: [MATCH,DIRECT]").unwrap());
    }

    #[test]
    fn proxies() {
        let mut config = parse_mapping(
            "proxies: [{name: a, type: ss}, {name: b, type: ss}, {name: c, type: ss}]\n\
             proxy-groups:\n\
             - {name: auto, type: url-test, proxies: [a, b, c]}\n\
             - {name: sel, type: select, proxies: [auto, b, DIRECT]}\n\
             - {name: sel2, type: select, proxies: [a]}",
        )
        .unwrap();
        let w = apply(
            &mut config,
            Target::Proxies,
            &patch(
                "prepend: [{name: n1, type: http}, {name: b, type: http}]\n\
                 append: [{name: n2, type: socks5}, plain]\n\
                 delete: [a, {name: b}]",
            ),
        );
        assert_eq!(w, ["ignored an entry without a `name` in `append`"]);
        let expected = parse_mapping(
            "proxies: [{name: n1, type: http}, {name: b, type: http}, {name: c, type: ss}, {name: n2, type: socks5}]\n\
             proxy-groups:\n\
             - {name: auto, type: url-test, proxies: [b, c]}\n\
             - {name: sel, type: select, proxies: [n1, n2, auto, b, DIRECT]}\n\
             - {name: sel2, type: select, proxies: []}",
        )
        .unwrap();
        assert_eq!(config, expected);
    }

    #[test]
    fn groups() {
        let mut config = parse_mapping(
            "proxy-groups:\n\
             - {name: g1, type: select, proxies: [g2, DIRECT]}\n\
             - {name: g2, type: select, proxies: [DIRECT]}",
        )
        .unwrap();
        apply(&mut config, Target::Groups, &patch("delete: [g2]\nappend: [{name: g3, type: select, proxies: [g1]}]"));
        let expected = parse_mapping(
            "proxy-groups:\n\
             - {name: g1, type: select, proxies: [DIRECT]}\n\
             - {name: g3, type: select, proxies: [g1]}",
        )
        .unwrap();
        assert_eq!(config, expected);
    }
}
