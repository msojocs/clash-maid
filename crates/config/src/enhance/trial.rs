//! 脚本试运行（docs/05-profiles.md §7.1）：用执行到这个脚本之前的中间配置运行它，按顶层键对比前后的配置。

use std::collections::HashMap;

use serde_yaml_ng::{Mapping, Value};

use super::script::{self, ScriptError, ScriptRun};
use super::{ChainLog, ChainLogLevel, EnhanceInput, Pipeline, ignored_changes};
use crate::profile::Uid;

#[derive(Clone, Debug, PartialEq)]
pub struct ScriptTrial {
    /// console 输出，然后是对由设置决定的字段的修改（实际生成时会被改回）
    pub logs: Vec<ChainLog>,
    /// 脚本返回的配置，写成 YAML
    pub result: Result<String, ScriptError>,
    /// 脚本出错时为空
    pub changes: Vec<KeyChange>,
}

/// 一个顶层键的变化
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyChange {
    pub key: String,
    /// 脚本执行前的值，None 表示新增的键
    pub before: Option<Shape>,
    /// 脚本返回的值，None 表示删除的键
    pub after: Option<Shape>,
    /// 前后都是列表或都是映射时，元素（映射为键）的增删改数量
    pub delta: Option<Delta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    /// 标量写成 YAML
    Scalar(String),
    List(usize),
    Map(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delta {
    pub added: usize,
    pub removed: usize,
    /// 只用于映射：两边都有、值不同的键。列表的元素修改算一删一增
    pub changed: usize,
}

/// 试运行增强链中的脚本 `uid`，要试的代码作为它的内容放在 `input` 里。`uid` 不是增强链中的脚本时返回 None。
pub fn try_script(input: EnhanceInput<'_>, uid: &Uid) -> Option<ScriptTrial> {
    let (mut pipeline, steps) = Pipeline::prepare(input);
    let at = steps.iter().position(|s| s.script && s.item.uid == *uid)?;
    for step in &steps[..at] {
        pipeline.run(step);
    }
    let Pipeline { config, profile_name, authority, script_limits, .. } = pipeline;
    let ScriptRun { result, mut logs } =
        script::run_script(&steps[at].item.text, &config, &profile_name, &script_limits);
    let output = match result {
        Ok(output) => output,
        Err(e) => return Some(ScriptTrial { logs, result: Err(e), changes: Vec::new() }),
    };
    let before = authority.read(&config);
    let ignored = ignored_changes(&authority, &before, &output);
    logs.extend(ignored.into_iter().map(|message| ChainLog { level: ChainLogLevel::Warn, message }));
    let changes = top_level_changes(&config, &output);
    let result = serde_yaml_ng::to_string(&output).map_err(|e| ScriptError::Convert(e.to_string()));
    Some(ScriptTrial { logs, result, changes })
}

/// 新增和修改的键按结果中的顺序，删除的键排在最后
fn top_level_changes(before: &Mapping, after: &Mapping) -> Vec<KeyChange> {
    let changed = after.iter().filter(|(k, v)| before.get(*k) != Some(*v)).map(|(k, v)| (k, before.get(k), Some(v)));
    let removed = before.iter().filter(|(k, _)| !after.contains_key(*k)).map(|(k, v)| (k, Some(v), None));
    changed
        .chain(removed)
        .map(|(key, old, new)| KeyChange {
            key: key.as_str().map_or_else(|| scalar(key), str::to_owned),
            before: old.map(shape),
            after: new.map(shape),
            delta: old.zip(new).and_then(|(old, new)| delta(old, new)),
        })
        .collect()
}

fn shape(value: &Value) -> Shape {
    match value {
        Value::Sequence(s) => Shape::List(s.len()),
        Value::Mapping(m) => Shape::Map(m.len()),
        Value::Tagged(t) => shape(&t.value),
        v => Shape::Scalar(scalar(v)),
    }
}

fn scalar(value: &Value) -> String {
    serde_yaml_ng::to_string(value).map(|s| s.trim_end().to_owned()).unwrap_or_default()
}

fn delta(before: &Value, after: &Value) -> Option<Delta> {
    match (before, after) {
        (Value::Sequence(old), Value::Sequence(new)) => {
            // 按值计数，相同的元素可以出现多次
            let mut counts: HashMap<&Value, isize> = HashMap::new();
            for v in old {
                *counts.entry(v).or_default() += 1;
            }
            for v in new {
                *counts.entry(v).or_default() -= 1;
            }
            let mut delta = Delta::default();
            for count in counts.into_values() {
                if count > 0 {
                    delta.removed += count.unsigned_abs();
                } else {
                    delta.added += count.unsigned_abs();
                }
            }
            Some(delta)
        }
        (Value::Mapping(old), Value::Mapping(new)) => Some(Delta {
            added: new.keys().filter(|k| !old.contains_key(*k)).count(),
            removed: old.keys().filter(|k| !new.contains_key(*k)).count(),
            changed: new.iter().filter(|(k, v)| old.get(*k).is_some_and(|o| o != *v)).count(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::DnsConfig;
    use crate::enhance::{ChainItem, GlobalChain, LoadedProfile, LocalController, ProfileChain, ScriptLimits};
    use crate::settings::AppSettings;
    use crate::yaml::parse_mapping;

    fn item(uid: &str, text: &str) -> Option<ChainItem> {
        Some(ChainItem { uid: uid.into(), text: text.into() })
    }

    fn trial(chain: ProfileChain, global: GlobalChain, uid: &str) -> Option<ScriptTrial> {
        let base = parse_mapping("mode: rule").unwrap();
        let settings = AppSettings::default();
        let dns = DnsConfig::default();
        let controller = LocalController::Unix("/run/cg.sock".into());
        let profile = "proxies: [{ name: a, type: direct }]\nrules: ['MATCH,DIRECT']\nhosts: { x: 1.1.1.1 }";
        try_script(
            EnhanceInput {
                profile: Some(LoadedProfile {
                    uid: "R1".into(),
                    name: "Demo".into(),
                    config: parse_mapping(profile).unwrap(),
                }),
                chain,
                global,
                base: &base,
                settings: &settings,
                dns: &dns,
                controller: &controller,
                script_limits: ScriptLimits::default(),
            },
            &uid.into(),
        )
    }

    #[test]
    fn runs_with_the_config_before_the_script() {
        let global = GlobalChain {
            merge: item("Merge", "from-merge: 1"),
            script: item("Script", "function main(c) { c['from-global'] = true; return c; }"),
        };
        let chain = ProfileChain {
            merge: item("m1", "from-chain: 1"),
            script: item(
                "s1",
                r#"function main(c, name) {
                    console.log(name, c['from-global'], c['from-chain']);
                    c.rules.unshift('DOMAIN,a.com,DIRECT', 'DOMAIN,b.com,DIRECT');
                    c.proxies[0].udp = true;
                    delete c.hosts;
                    c.mode = 'global';
                    c.added = 'x';
                    return c;
                }"#,
            ),
            ..Default::default()
        };
        let t = trial(chain, global, "s1").unwrap();
        let messages: Vec<_> = t.logs.iter().map(|l| (l.level, l.message.as_str())).collect();
        assert_eq!(
            messages,
            [
                (ChainLogLevel::Log, "Demo true 1"),
                (ChainLogLevel::Warn, "ignored change to `mode`: controlled by app settings"),
            ]
        );
        assert!(t.result.unwrap().contains("a.com"));

        let summary: Vec<_> = t.changes.iter().map(|c| (c.key.as_str(), &c.before, &c.after, c.delta)).collect();
        let d = |added, removed, changed| Some(Delta { added, removed, changed });
        assert_eq!(
            summary,
            [
                ("proxies", &Some(Shape::List(1)), &Some(Shape::List(1)), d(1, 1, 0)),
                ("rules", &Some(Shape::List(1)), &Some(Shape::List(3)), d(2, 0, 0)),
                ("mode", &Some(Shape::Scalar("rule".into())), &Some(Shape::Scalar("global".into())), None),
                ("added", &None, &Some(Shape::Scalar("x".into())), None),
                ("hosts", &Some(Shape::Map(1)), &None, None),
            ]
        );
    }

    #[test]
    fn errors_and_missing_scripts() {
        let chain = ProfileChain {
            script: item("s1", "function main(c) { console.warn('before'); throw new Error('boom'); }"),
            ..Default::default()
        };
        let t = trial(chain.clone(), GlobalChain::default(), "s1").unwrap();
        assert_eq!(t.logs[0].message, "before");
        assert!(t.result.unwrap_err().to_string().contains("boom"));
        assert!(t.changes.is_empty());

        assert!(trial(chain.clone(), GlobalChain::default(), "s2").is_none());
        // merge 不能试运行
        let chain = ProfileChain { merge: item("m1", "a: 1"), ..chain };
        assert!(trial(chain, GlobalChain::default(), "m1").is_none());
    }

    #[test]
    fn map_and_list_deltas() {
        let before = parse_mapping("m: { a: 1, b: 2, c: 3 }\nl: [x, x, y]\nsame: [1]").unwrap();
        let after = parse_mapping("m: { a: 1, b: 5, d: 4 }\nl: [y, x, z]\nsame: [1]").unwrap();
        let changes = top_level_changes(&before, &after);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].delta, Some(Delta { added: 1, removed: 1, changed: 1 }));
        assert_eq!(changes[1].delta, Some(Delta { added: 1, removed: 1, changed: 0 }));

        // 只调换顺序
        let after = parse_mapping("m: { a: 1, b: 2, c: 3 }\nl: [y, x, x]\nsame: [1]").unwrap();
        let changes = top_level_changes(&before, &after);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].delta, Some(Delta::default()));
    }
}
