//! 规则的类型、解析和 payload 校验，供规则的可视化编辑使用（docs/05-profiles.md §7.2）。
//! 依据 mihomo 的规则文档编写，只检查明显的格式错误，其余交给内核校验。

use std::fmt;
use std::net::IpAddr;

/// payload 的格式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Payload {
    /// 域名、关键字、通配符、正则、进程名等，不做格式检查
    Text,
    /// `地址/前缀长度`
    Cidr,
    Asn,
    /// `/` 分隔的端口或端口范围，例如 `80/443/8000-9000`
    Port,
    /// 与端口相同的写法
    Uid,
    Dscp,
    Network,
    /// rule-provider 的名字
    RuleSet,
    /// 括号包起来的子规则，例如 `((DOMAIN,a.com),(NETWORK,udp))`
    Logic,
    /// MATCH 没有 payload
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleType {
    pub name: &'static str,
    pub payload: Payload,
    /// 可以加 `no-resolve`
    pub no_resolve: bool,
}

const fn ty(name: &'static str, payload: Payload) -> RuleType {
    RuleType { name, payload, no_resolve: false }
}

const fn resolvable(name: &'static str, payload: Payload) -> RuleType {
    RuleType { name, payload, no_resolve: true }
}

pub const RULE_TYPES: &[RuleType] = &[
    ty("DOMAIN", Payload::Text),
    ty("DOMAIN-SUFFIX", Payload::Text),
    ty("DOMAIN-KEYWORD", Payload::Text),
    ty("DOMAIN-WILDCARD", Payload::Text),
    ty("DOMAIN-REGEX", Payload::Text),
    ty("GEOSITE", Payload::Text),
    resolvable("IP-CIDR", Payload::Cidr),
    resolvable("IP-CIDR6", Payload::Cidr),
    resolvable("IP-SUFFIX", Payload::Cidr),
    resolvable("IP-ASN", Payload::Asn),
    resolvable("GEOIP", Payload::Text),
    ty("SRC-GEOIP", Payload::Text),
    ty("SRC-IP-ASN", Payload::Asn),
    ty("SRC-IP-CIDR", Payload::Cidr),
    ty("SRC-IP-SUFFIX", Payload::Cidr),
    ty("DST-PORT", Payload::Port),
    ty("SRC-PORT", Payload::Port),
    ty("IN-PORT", Payload::Port),
    ty("IN-TYPE", Payload::Text),
    ty("IN-USER", Payload::Text),
    ty("IN-NAME", Payload::Text),
    ty("PROCESS-PATH", Payload::Text),
    ty("PROCESS-PATH-WILDCARD", Payload::Text),
    ty("PROCESS-PATH-REGEX", Payload::Text),
    ty("PROCESS-NAME", Payload::Text),
    ty("PROCESS-NAME-WILDCARD", Payload::Text),
    ty("PROCESS-NAME-REGEX", Payload::Text),
    ty("UID", Payload::Uid),
    ty("NETWORK", Payload::Network),
    ty("DSCP", Payload::Dscp),
    resolvable("RULE-SET", Payload::RuleSet),
    ty("AND", Payload::Logic),
    ty("OR", Payload::Logic),
    ty("NOT", Payload::Logic),
    ty("SUB-RULE", Payload::Logic),
    ty("MATCH", Payload::None),
];

/// 规则可以直接指向的内置策略
pub const BUILTIN_TARGETS: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE"];

pub const NO_RESOLVE: &str = "no-resolve";

/// 不区分大小写
pub fn rule_type(name: &str) -> Option<&'static RuleType> {
    RULE_TYPES.iter().find(|t| t.name.eq_ignore_ascii_case(name))
}

/// `类型,payload,目标[,参数...]`；MATCH 没有 payload
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub kind: String,
    pub payload: String,
    pub target: String,
    pub params: Vec<String>,
}

impl Rule {
    /// 格式不对时返回 None。各段去掉两端空白；逻辑规则的 payload 是一对完整的括号，里面可以有逗号。
    pub fn parse(text: &str) -> Option<Self> {
        let (kind, rest) = text.split_once(',')?;
        let kind = kind.trim();
        let rest = rest.trim_start();
        let (payload, rest) = match rule_type(kind).map(|t| t.payload) {
            Some(Payload::None) => ("", rest),
            Some(Payload::Logic) => {
                let end = closing_paren(rest)?;
                let (payload, rest) = rest.split_at(end + 1);
                (payload, rest.trim_start().strip_prefix(',')?)
            }
            _ => rest.split_once(',')?,
        };
        let mut parts = rest.split(',').map(str::trim);
        let target = parts.next().filter(|t| !t.is_empty())?;
        Some(Self {
            kind: kind.to_owned(),
            payload: payload.trim().to_owned(),
            target: target.to_owned(),
            params: parts.map(str::to_owned).collect(),
        })
    }

    pub fn no_resolve(&self) -> bool {
        self.params.iter().any(|p| p == NO_RESOLVE)
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.kind)?;
        if !self.payload.is_empty() {
            write!(f, ",{}", self.payload)?;
        }
        write!(f, ",{}", self.target)?;
        for param in &self.params {
            write!(f, ",{param}")?;
        }
        Ok(())
    }
}

/// 以 `(` 开头时，与它配对的 `)` 的位置
fn closing_paren(text: &str) -> Option<usize> {
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RuleError {
    #[error("the payload is empty")]
    Empty,
    #[error("the payload must not contain a comma")]
    Comma,
    #[error("expected an address with a prefix length, such as 10.0.0.0/8")]
    Cidr,
    #[error("expected an AS number")]
    Asn,
    #[error("expected ports or port ranges separated by `/`")]
    Port,
    #[error("expected user ids or ranges separated by `/`")]
    Uid,
    #[error("expected DSCP values from 0 to 63")]
    Dscp,
    #[error("expected tcp or udp")]
    Network,
    #[error("expected sub-rules in balanced parentheses")]
    Logic,
}

/// 检查 payload 的格式；MATCH 总是通过
pub fn validate(kind: &RuleType, payload: &str) -> Result<(), RuleError> {
    let payload = payload.trim();
    if kind.payload == Payload::None {
        return Ok(());
    }
    if payload.is_empty() {
        return Err(RuleError::Empty);
    }
    if kind.payload == Payload::Logic {
        return match closing_paren(payload) {
            Some(end) if end == payload.len() - 1 => Ok(()),
            _ => Err(RuleError::Logic),
        };
    }
    if payload.contains(',') {
        return Err(RuleError::Comma);
    }
    let (ok, error) = match kind.payload {
        Payload::Cidr => (is_cidr(payload), RuleError::Cidr),
        Payload::Asn => (payload.parse::<u32>().is_ok(), RuleError::Asn),
        Payload::Port => (is_ranges(payload, u16::MAX.into()), RuleError::Port),
        Payload::Uid => (is_ranges(payload, u32::MAX.into()), RuleError::Uid),
        Payload::Dscp => (is_ranges(payload, 63), RuleError::Dscp),
        Payload::Network => {
            (payload.eq_ignore_ascii_case("tcp") || payload.eq_ignore_ascii_case("udp"), RuleError::Network)
        }
        Payload::Text | Payload::RuleSet | Payload::Logic | Payload::None => return Ok(()),
    };
    if ok { Ok(()) } else { Err(error) }
}

fn is_cidr(text: &str) -> bool {
    let Some((addr, prefix)) = text.split_once('/') else { return false };
    let Ok(addr) = addr.parse::<IpAddr>() else { return false };
    let max = if addr.is_ipv4() { 32 } else { 128 };
    prefix.parse::<u8>().is_ok_and(|p| p <= max)
}

/// `n` 或 `a-b`（a ≤ b），用 `/` 分隔
fn is_ranges(text: &str, max: u64) -> bool {
    let value = |s: &str| s.trim().parse::<u64>().ok().filter(|v| *v <= max);
    text.split('/').all(|part| match part.split_once('-') {
        Some((a, b)) => value(a).zip(value(b)).is_some_and(|(a, b)| a <= b),
        None => value(part).is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(kind: &str, payload: &str, target: &str, params: &[&str]) -> Rule {
        Rule {
            kind: kind.into(),
            payload: payload.into(),
            target: target.into(),
            params: params.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn parse_and_format() {
        let cases = [
            ("DOMAIN-SUFFIX,example.org,Proxy", rule("DOMAIN-SUFFIX", "example.org", "Proxy", &[])),
            (" IP-CIDR , 10.0.0.0/8 , DIRECT , no-resolve", rule("IP-CIDR", "10.0.0.0/8", "DIRECT", &["no-resolve"])),
            ("MATCH,Final", rule("MATCH", "", "Final", &[])),
            ("AND,((DOMAIN,a.b),(NETWORK,udp)),REJECT", rule("AND", "((DOMAIN,a.b),(NETWORK,udp))", "REJECT", &[])),
            ("SUB-RULE,(NETWORK,tcp),sub", rule("SUB-RULE", "(NETWORK,tcp)", "sub", &[])),
            // 不认识的类型按普通规则拆分
            ("FUTURE,x,y,z", rule("FUTURE", "x", "y", &["z"])),
        ];
        for (text, expected) in cases {
            let parsed = Rule::parse(text).unwrap();
            assert_eq!(parsed, expected, "{text}");
            assert_eq!(Rule::parse(&parsed.to_string()).unwrap(), parsed);
        }
        assert!(Rule::parse(" IP-CIDR,1.1.1.1/32,DIRECT,no-resolve").unwrap().no_resolve());
        assert_eq!(rule("MATCH", "", "Final", &[]).to_string(), "MATCH,Final");

        for bad in ["MATCH", "DOMAIN,a.com", "DOMAIN,a.com,", "OR,((DOMAIN,a),DIRECT", "NOT,DOMAIN,DIRECT"] {
            assert_eq!(Rule::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn rule_types() {
        assert_eq!(rule_type("domain-suffix").unwrap().name, "DOMAIN-SUFFIX");
        assert!(rule_type("GEOIP").unwrap().no_resolve);
        assert!(!rule_type("DOMAIN").unwrap().no_resolve);
        assert!(rule_type("NOPE").is_none());
        let names: std::collections::HashSet<_> = RULE_TYPES.iter().map(|t| t.name).collect();
        assert_eq!(names.len(), RULE_TYPES.len());
    }

    #[test]
    fn payload_validation() {
        let check = |kind: &str, payload: &str| validate(rule_type(kind).unwrap(), payload);
        let ok = [
            ("DOMAIN", "a.example"),
            ("IP-CIDR", "192.168.0.0/16"),
            ("IP-CIDR6", "2001:db8::/32"),
            ("IP-ASN", "13335"),
            ("DST-PORT", "80/443/8000-9000"),
            ("UID", "1000-2000"),
            ("DSCP", "46"),
            ("NETWORK", "UDP"),
            ("OR", "((DOMAIN,a),(DOMAIN,b))"),
            ("MATCH", ""),
        ];
        for (kind, payload) in ok {
            assert_eq!(check(kind, payload), Ok(()), "{kind},{payload}");
        }
        let bad = [
            ("DOMAIN", " ", RuleError::Empty),
            ("DOMAIN", "a,b", RuleError::Comma),
            ("IP-CIDR", "10.0.0.1", RuleError::Cidr),
            ("IP-CIDR", "10.0.0.0/33", RuleError::Cidr),
            ("IP-CIDR6", "::/129", RuleError::Cidr),
            ("SRC-IP-CIDR", "host/8", RuleError::Cidr),
            ("IP-ASN", "AS13335", RuleError::Asn),
            ("DST-PORT", "65536", RuleError::Port),
            ("SRC-PORT", "90-80", RuleError::Port),
            ("IN-PORT", "80//81", RuleError::Port),
            ("DSCP", "64", RuleError::Dscp),
            ("NETWORK", "icmp", RuleError::Network),
            ("AND", "(DOMAIN,a)),(x)", RuleError::Logic),
            ("NOT", "DOMAIN,a", RuleError::Logic),
        ];
        for (kind, payload, error) in bad {
            assert_eq!(check(kind, payload), Err(error), "{kind},{payload}");
        }
    }
}
