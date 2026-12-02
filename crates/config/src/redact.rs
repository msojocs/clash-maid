//! 诊断信息的脱敏（docs/01-overview.md §8）：去掉密码、密钥、订阅链接里的 token 这类不该交给别人的内容，
//! 保留排查问题需要的结构。

use serde_yaml_ng::{Mapping, Value};

use crate::subscription::mask_url;

pub const MASK: &str = "***";

/// 值需要整个隐藏的键，统一成小写、`-` 分隔后比较，`xxx-<名字>` 也算
const SENSITIVE: [&str; 15] = [
    "secret",
    "password",
    "passwd",
    "token",
    "username",
    "uuid",
    "psk",
    "key",
    "short-id",
    "auth",
    "auth-str",
    "authentication",
    "authorization",
    "cookie",
    "webdav-url",
];

/// 只隐藏用户信息、查询参数和像 token 的路径段的链接；其他协议（分享链接）整个隐藏
const PLAIN_SCHEMES: [&str; 14] =
    ["http", "https", "ws", "wss", "tls", "quic", "tcp", "udp", "h3", "dhcp", "socks4", "socks5", "socks5h", "file"];

pub fn is_sensitive(key: &str) -> bool {
    let key = key.trim().to_lowercase().replace('_', "-");
    SENSITIVE.iter().any(|name| key == *name || key.strip_suffix(name).is_some_and(|head| head.ends_with('-')))
}

/// 递归脱敏：敏感键的值换成 [`MASK`]（空值、布尔值保留，看得出有没有设置），字符串里的链接按 [`text`] 处理
pub fn value(value: &mut Value) {
    match value {
        Value::Mapping(map) => {
            for (key, item) in map.iter_mut() {
                if key.as_str().is_some_and(is_sensitive) {
                    mask(item);
                } else {
                    self::value(item);
                }
            }
        }
        Value::Sequence(items) => items.iter_mut().for_each(self::value),
        Value::Tagged(tagged) => self::value(&mut tagged.value),
        Value::String(s) if s.contains("://") => *s = text(s),
        _ => {}
    }
}

/// 运行配置只留结构：节点只留名字和类型，规则和 provider 的内联内容只留条数，再按 [`value`] 脱敏
pub fn runtime_config(config: &Mapping) -> Value {
    let mut config = config.clone();
    if let Some(Value::Sequence(proxies)) = config.get_mut("proxies") {
        for proxy in proxies.iter_mut().filter_map(Value::as_mapping_mut) {
            proxy.retain(|key, _| matches!(key.as_str(), Some("name" | "type")));
        }
    }
    count(&mut config, "rules");
    if let Some(Value::Mapping(sets)) = config.get_mut("sub-rules") {
        let names: Vec<Value> = sets.keys().cloned().collect();
        names.iter().for_each(|name| count(sets, name));
    }
    for key in ["proxy-providers", "rule-providers"] {
        if let Some(Value::Mapping(providers)) = config.get_mut(key) {
            providers.values_mut().filter_map(Value::as_mapping_mut).for_each(|p| count(p, "payload"));
        }
    }
    let mut config = Value::Mapping(config);
    value(&mut config);
    config
}

/// 序列换成条数
fn count<K: serde_yaml_ng::mapping::Index + ?Sized>(map: &mut Mapping, key: &K) {
    if let Some(item) = map.get_mut(key)
        && let Value::Sequence(items) = item
    {
        *item = Value::String(format!("({} items)", items.len()));
    }
}

fn mask(value: &mut Value) {
    match value {
        Value::Null | Value::Bool(_) => {}
        Value::String(s) if s.is_empty() => {}
        Value::Sequence(items) if items.is_empty() => {}
        Value::Mapping(map) if map.is_empty() => {}
        _ => *value = Value::String(MASK.to_owned()),
    }
}

/// 隐藏文本中链接的敏感部分
pub fn text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let start = rest[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .last()
            .map_or(at, |(i, _)| i);
        let len = rest[at..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>'))
            .unwrap_or(rest.len() - at);
        let url = rest[start..at + len].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        out.push_str(&rest[..start]);
        if start == at {
            // 没有协议名，不是链接
            out.push_str("://");
            rest = &rest[at + 3..];
            continue;
        }
        let scheme = rest[start..at].to_lowercase();
        if PLAIN_SCHEMES.contains(&scheme.as_str()) {
            out.push_str(&mask_url(url));
        } else {
            out.push_str(&rest[start..at + 3]);
            out.push_str(MASK);
        }
        rest = &rest[start + url.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_keys() {
        for key in ["secret", "Password", "obfs-password", "private_key", "pre-shared-key", "auth-str", "webdav_url"] {
            assert!(is_sensitive(key), "{key}");
        }
        for key in ["hotkeys", "monkey", "keep-alive-interval", "author", "external-controller", "url", "server"] {
            assert!(!is_sensitive(key), "{key}");
        }
    }

    #[test]
    fn masks_values() {
        let mut doc: Value = serde_yaml_ng::from_str(
            "secret: s3cret\nport: 7897\nproxies:\n  - { name: a, password: 123456, uuid: abc, tls: true }\n\
             listeners: [{ users: [{ username: u, password: p }] }]\nauthentication: [\"u:p\"]\n\
             empty: { token: '', key: ~ }\nurl: https://user:pw@example.com/sub?token=abc&flag\n\
             note: plain text\n",
        )
        .unwrap();
        value(&mut doc);
        let expected: Value = serde_yaml_ng::from_str(
            "secret: '***'\nport: 7897\nproxies:\n  - { name: a, password: '***', uuid: '***', tls: true }\n\
             listeners: [{ users: [{ username: '***', password: '***' }] }]\nauthentication: '***'\n\
             empty: { token: '', key: ~ }\nurl: 'https://***@example.com/sub?token=***&flag'\n\
             note: plain text\n",
        )
        .unwrap();
        assert_eq!(doc, expected);
    }

    #[test]
    fn keeps_the_shape_of_runtime_configs() {
        let config = crate::yaml::parse_mapping(
            "mixed-port: 7897\nsecret: abc\n\
             proxies:\n  - { name: hk, type: ss, server: 1.2.3.4, port: 8388, cipher: aes-128-gcm, password: p }\n\
             proxy-groups: [{ name: Main, type: select, proxies: [hk, DIRECT] }]\n\
             proxy-providers: { sub: { type: http, url: 'https://example.com/s?token=t', path: ./p.yaml } }\n\
             rule-providers: { inline: { type: inline, behavior: domain, payload: [a.com, b.com] } }\n\
             rules: ['DOMAIN,a.com,DIRECT', 'MATCH,Main']\nsub-rules: { s1: ['MATCH,DIRECT'] }\n",
        )
        .unwrap();
        let expected: Value = serde_yaml_ng::from_str(
            "mixed-port: 7897\nsecret: '***'\nproxies:\n  - { name: hk, type: ss }\n\
             proxy-groups: [{ name: Main, type: select, proxies: [hk, DIRECT] }]\n\
             proxy-providers: { sub: { type: http, url: 'https://example.com/s?token=***', path: ./p.yaml } }\n\
             rule-providers: { inline: { type: inline, behavior: domain, payload: (2 items) } }\n\
             rules: (2 items)\nsub-rules: { s1: (1 items) }\n",
        )
        .unwrap();
        assert_eq!(runtime_config(&config), expected);
    }

    #[test]
    fn masks_links_in_text() {
        assert_eq!(
            text("error sending request for url (https://sub.example.com/api/v1/client/0123456789abcdef0123?token=x)."),
            "error sending request for url (https://sub.example.com/api/v1/client/***?token=***)."
        );
        assert_eq!(
            text("import vmess://eyJhZGQiOiIxLjIuMy40In0= and ss://YWVz@1.2.3.4:8388#hk"),
            "import vmess://*** and ss://***"
        );
        assert_eq!(
            text("dns tls://1.1.1.1:853, url=\"https://a.example/x?k=v\""),
            "dns tls://1.1.1.1:853, url=\"https://a.example/x?k=***\""
        );
        assert_eq!(text("odd :// here, http://"), "odd :// here, http://");
        assert_eq!(text("没有链接"), "没有链接");
    }
}
