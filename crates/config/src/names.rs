//! 配置中可以被规则和代理组引用的名字，供可视化编辑的下拉框使用（docs/05-profiles.md §7.2）。

use serde_yaml_ng::{Mapping, Value};

use crate::yaml;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigNames {
    pub proxies: Vec<String>,
    pub groups: Vec<String>,
    pub proxy_providers: Vec<String>,
    pub rule_providers: Vec<String>,
    pub sub_rules: Vec<String>,
}

impl ConfigNames {
    pub fn of(config: &Mapping) -> Self {
        let named = |key: &str| -> Vec<String> {
            let list = config.get(key).and_then(Value::as_sequence).into_iter().flatten();
            list.filter_map(yaml::name_of).map(str::to_owned).collect()
        };
        let keys = |key: &str| -> Vec<String> {
            let map = config.get(key).and_then(Value::as_mapping).into_iter().flatten();
            map.filter_map(|(k, _)| k.as_str()).map(str::to_owned).collect()
        };
        Self {
            proxies: named("proxies"),
            groups: named("proxy-groups"),
            proxy_providers: keys("proxy-providers"),
            rule_providers: keys("rule-providers"),
            sub_rules: keys("sub-rules"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_mapping;

    #[test]
    fn collects_names_in_order() {
        let config = parse_mapping(
            "proxies: [{name: b, type: ss}, {type: ss}, {name: a, type: ss}]\n\
             proxy-groups: [{name: G, type: select}]\n\
             proxy-providers: {p1: {}}\n\
             rule-providers: {r2: {}, r1: {}}\n\
             sub-rules: {s: ['MATCH,DIRECT']}",
        )
        .unwrap();
        let names = ConfigNames::of(&config);
        assert_eq!(names.proxies, ["b", "a"]);
        assert_eq!(names.groups, ["G"]);
        assert_eq!(names.proxy_providers, ["p1"]);
        assert_eq!(names.rule_providers, ["r2", "r1"]);
        assert_eq!(names.sub_rules, ["s"]);
        assert_eq!(ConfigNames::of(&parse_mapping("proxies: x").unwrap()), ConfigNames::default());
    }
}
