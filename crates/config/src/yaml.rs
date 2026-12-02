//! serde_yaml_ng 的小工具。注意 `Mapping::remove` 会打乱键的顺序，这里一律用 `shift_remove`。

use serde_yaml_ng::{Mapping, Value};

use crate::{ConfigError, Result};

/// 解析成顶层 Mapping。去掉 UTF-8 BOM；空文档或只有注释的文档视为空 Mapping。
pub fn parse_mapping(text: &str) -> Result<Mapping> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_yaml_ng::from_str::<Value>(text)? {
        Value::Null => Ok(Mapping::new()),
        Value::Mapping(map) => Ok(map),
        other => Err(ConfigError::Invalid(format!("expected a mapping at top level, found {}", kind(&other)))),
    }
}

pub fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "sequence",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => "tagged value",
    }
}

/// 取 `map[key]` 作为 Mapping；不存在或类型不对时替换成空 Mapping
pub fn mapping_mut<'a>(map: &'a mut Mapping, key: &str) -> &'a mut Mapping {
    let slot = map.entry(key.into()).or_insert(Value::Null);
    if !slot.is_mapping() {
        *slot = Value::Mapping(Mapping::new());
    }
    match slot {
        Value::Mapping(m) => m,
        _ => unreachable!(),
    }
}

pub fn get_path<'a>(map: &'a Mapping, path: &[String]) -> Option<&'a Value> {
    let (last, parents) = path.split_last()?;
    let mut cur = map;
    for key in parents {
        cur = cur.get(key.as_str())?.as_mapping()?;
    }
    cur.get(last.as_str())
}

/// `None` 表示删除。中间层不是 Mapping 时会被替换。
pub fn set_path(map: &mut Mapping, path: &[String], value: Option<Value>) {
    let Some((last, parents)) = path.split_last() else { return };
    let mut cur = map;
    for key in parents {
        if value.is_none() {
            match cur.get_mut(key.as_str()).and_then(Value::as_mapping_mut) {
                Some(next) => cur = next,
                None => return,
            }
        } else {
            cur = mapping_mut(cur, key);
        }
    }
    match value {
        Some(v) => {
            cur.insert(last.as_str().into(), v);
        }
        None => {
            cur.shift_remove(last.as_str());
        }
    }
}

pub fn str_of<'a>(map: &'a Mapping, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// 序列元素的 `name` 字段（节点、代理组）
pub fn name_of(item: &Value) -> Option<&str> {
    item.as_mapping().and_then(|m| str_of(m, "name"))
}

/// 增强项里“空”的值：null 或空字符串
pub fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// YAML → JSON，供脚本使用。非字符串的键（数字、布尔）转成字符串。
pub fn to_json(value: &Value) -> Result<serde_json::Value, String> {
    Ok(match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else if let Some(u) = n.as_u64() {
                u.into()
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                serde_json::Number::from_f64(f).map(serde_json::Value::Number).ok_or("NaN or infinity")?
            }
        }
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Sequence(seq) => serde_json::Value::Array(seq.iter().map(to_json).collect::<Result<_, _>>()?),
        Value::Mapping(map) => serde_json::Value::Object(mapping_to_json(map)?),
        Value::Tagged(tagged) => to_json(&tagged.value)?,
    })
}

pub fn mapping_to_json(map: &Mapping) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let mut out = serde_json::Map::with_capacity(map.len());
    for (k, v) in map {
        let key = match k {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            other => return Err(format!("unsupported mapping key of type {}", kind(other))),
        };
        out.insert(key, to_json(v)?);
    }
    Ok(out)
}

/// JSON → YAML。JS 只有 f64，超出 i32 的整数会以浮点形式返回，这里把没有小数部分的数还原成整数。
pub fn from_json(value: serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else if let Some(u) = n.as_u64() {
                u.into()
            } else {
                let f = n.as_f64().unwrap_or_default();
                const EXACT: f64 = (1u64 << 53) as f64;
                if f.fract() == 0.0 && f.abs() <= EXACT { (f as i64).into() } else { f.into() }
            }
        }
        serde_json::Value::String(s) => Value::String(s),
        serde_json::Value::Array(arr) => Value::Sequence(arr.into_iter().map(from_json).collect()),
        serde_json::Value::Object(obj) => {
            Value::Mapping(obj.into_iter().map(|(k, v)| (Value::String(k), from_json(v))).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> Vec<String> {
        p.split('.').map(str::to_owned).collect()
    }

    #[test]
    fn parse_variants() {
        assert!(parse_mapping("").unwrap().is_empty());
        assert!(parse_mapping("# only comments\n").unwrap().is_empty());
        assert_eq!(parse_mapping("\u{feff}a: 1").unwrap().len(), 1);
        assert!(parse_mapping("- 1").is_err());
        assert!(parse_mapping("a: [").is_err());
    }

    #[test]
    fn paths() {
        let mut m = parse_mapping("tun: { enable: true }\nmode: rule").unwrap();
        assert_eq!(get_path(&m, &path("tun.enable")), Some(&Value::Bool(true)));
        set_path(&mut m, &path("dns.enable"), Some(true.into()));
        assert_eq!(get_path(&m, &path("dns.enable")), Some(&Value::Bool(true)));
        set_path(&mut m, &path("tun.enable"), None);
        assert!(get_path(&m, &path("tun.enable")).is_none());
        // 删除不存在的路径不会创建中间层
        set_path(&mut m, &path("a.b"), None);
        assert!(!m.contains_key("a"));
        // 删除保持其余键的顺序
        set_path(&mut m, &path("tun"), None);
        let keys: Vec<_> = m.keys().filter_map(Value::as_str).collect();
        assert_eq!(keys, ["mode", "dns"]);
    }

    #[test]
    fn json_round_trip() {
        let m = parse_mapping("a: 1\nb: 1.5\nc: [x, null]\n1: true\nbig: 5368709120").unwrap();
        let json = to_json(&Value::Mapping(m)).unwrap();
        assert_eq!(json["1"], serde_json::Value::Bool(true));
        // 模拟 JS 把大整数变成浮点
        let mut json = json;
        json["big"] = serde_json::json!(5368709120.0);
        let back = from_json(json);
        assert_eq!(back["big"], Value::from(5368709120i64));
        assert_eq!(back["b"], Value::from(1.5));
    }
}
