//! 订阅下载结果的解析（docs/05-profiles.md §4.2）。下载本身由 cg-core 负责。

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde_yaml_ng::Mapping;

use crate::profile::SubscriptionUsage;
use crate::yaml::parse_mapping;

/// 订阅正文的大小上限，超过时中止下载
pub const MAX_BODY_BYTES: usize = 32 << 20;

/// 默认 User-Agent。常见面板按 UA 中的 `clash`、`meta`、`mihomo` 决定返回格式。
pub fn default_user_agent() -> String {
    format!("clash-master/v{} (mihomo; clash.meta)", env!("CARGO_PKG_VERSION"))
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionError {
    #[error("the subscription is not valid YAML: {0}")]
    Yaml(String),
    #[error("the subscription contains neither `proxies` nor `proxy-providers`")]
    NotClash,
    #[error(
        "the subscription is a list of share links rather than a Clash config; \
         try appending `flag=clash` to the URL or changing the User-Agent"
    )]
    ShareLinks,
}

/// 校验订阅正文并解析成 Mapping
pub fn parse_body(text: &str) -> Result<Mapping, SubscriptionError> {
    match parse_mapping(text) {
        Ok(map) if map.contains_key("proxies") || map.contains_key("proxy-providers") => Ok(map),
        _ if looks_like_share_links(text) => Err(SubscriptionError::ShareLinks),
        Ok(_) => Err(SubscriptionError::NotClash),
        Err(e) => Err(SubscriptionError::Yaml(e.to_string())),
    }
}

const SHARE_SCHEMES: &[&str] = &[
    "ss",
    "ssr",
    "vmess",
    "vless",
    "trojan",
    "hysteria",
    "hysteria2",
    "hy2",
    "tuic",
    "wireguard",
    "wg",
    "anytls",
    "socks",
    "socks5",
];

/// 正文（或其 base64 解码结果）是否是一行一个的分享链接
pub fn looks_like_share_links(text: &str) -> bool {
    let text = text.trim().trim_start_matches('\u{feff}');
    if mostly_links(text) {
        return true;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return false;
    }
    const LENIENT: GeneralPurposeConfig =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    [GeneralPurpose::new(&alphabet::STANDARD, LENIENT), GeneralPurpose::new(&alphabet::URL_SAFE, LENIENT)]
        .iter()
        .filter_map(|engine| engine.decode(&compact).ok())
        .filter_map(|bytes| String::from_utf8(bytes).ok())
        .any(|decoded| mostly_links(&decoded))
}

fn mostly_links(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let links = lines
        .iter()
        .filter(|line| {
            line.split_once("://")
                .is_some_and(|(scheme, _)| SHARE_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()))
        })
        .count();
    links > 0 && links * 2 > lines.len()
}

/// 头名是否是 `subscription-userinfo`（包括 `x-subscription-userinfo` 这类变体）
pub fn is_userinfo_header(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with("subscription-userinfo")
}

/// `upload=…; download=…; total=…; expire=…`，缺少或无法解析的字段记为 0
pub fn parse_userinfo(value: &str) -> SubscriptionUsage {
    let mut usage = SubscriptionUsage::default();
    for part in value.split(';') {
        let Some((key, value)) = part.split_once('=') else { continue };
        let value = parse_count(value.trim());
        match key.trim().to_ascii_lowercase().as_str() {
            "upload" => usage.upload = value,
            "download" => usage.download = value,
            "total" => usage.total = value,
            "expire" => usage.expire = value,
            _ => {}
        }
    }
    usage
}

/// 有的面板输出浮点数或科学计数法
fn parse_count(s: &str) -> u64 {
    s.parse::<u64>().unwrap_or_else(|_| match s.parse::<f64>() {
        Ok(f) if f.is_finite() && f > 0.0 => f.min(u64::MAX as f64) as u64,
        _ => 0,
    })
}

/// 从 `content-disposition` 取文件名作为订阅名：优先 `filename*=UTF-8''…`，其次 `filename=`。
/// 去掉 `.yaml` / `.yml` 扩展名。
pub fn parse_content_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in value.split(';') {
        let Some((key, raw)) = part.split_once('=') else { continue };
        let raw = raw.trim().trim_matches('"');
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                // charset'language'value
                let encoded = raw.splitn(3, '\'').nth(2).unwrap_or(raw);
                extended = String::from_utf8(percent_decode(encoded)).ok();
            }
            "filename" => {
                let decoded = if raw.contains('%') { String::from_utf8(percent_decode(raw)).ok() } else { None };
                plain = Some(decoded.unwrap_or_else(|| raw.to_owned()));
            }
            _ => {}
        }
    }
    let name = extended.or(plain)?;
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    let stem = [".yaml", ".yml"]
        .iter()
        .find(|ext| lower.ends_with(*ext))
        .map_or(name, |ext| &name[..name.len() - ext.len()])
        .trim();
    (!stem.is_empty()).then(|| stem.to_owned())
}

/// 百分号解码，不认识的 `%` 原样保留
pub fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// `profile-update-interval`，单位小时，换算成分钟
pub fn parse_update_interval(value: &str) -> Option<u64> {
    let hours: f64 = value.trim().parse().ok()?;
    (hours.is_finite() && hours > 0.0).then(|| (hours * 60.0).round() as u64).filter(|m| *m > 0)
}

/// `profile-web-page-url`，只接受 http(s)
pub fn parse_web_page_url(value: &str) -> Option<String> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then(|| value.to_owned())
}

/// 日志脱敏：隐藏用户信息、查询参数的值、片段，以及路径中类似 token 的段
pub fn mask_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, url),
    };
    let (rest, fragment) = match rest.split_once('#') {
        Some((r, f)) => (r, Some(f)),
        None => (rest, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };

    let mut out = String::with_capacity(url.len());
    if let Some(scheme) = scheme {
        out.push_str(scheme);
        out.push_str("://");
    }
    match authority.rsplit_once('@') {
        Some((_, host)) => {
            out.push_str("***@");
            out.push_str(host);
        }
        None => out.push_str(authority),
    }
    let segments: Vec<&str> = path.split('/').map(|seg| if looks_like_token(seg) { "***" } else { seg }).collect();
    out.push_str(&segments.join("/"));
    if let Some(query) = query {
        out.push('?');
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, v)) if !v.is_empty() => format!("{k}=***"),
                _ => pair.to_owned(),
            })
            .collect();
        out.push_str(&pairs.join("&"));
    }
    if fragment.is_some_and(|f| !f.is_empty()) {
        out.push_str("#***");
    }
    out
}

fn looks_like_token(segment: &str) -> bool {
    segment.len() >= 16
        && segment.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'='))
        && segment.bytes().any(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_validation() {
        assert!(parse_body("proxies: []\n").is_ok());
        assert!(parse_body("proxy-providers: {}\n").is_ok());
        assert_eq!(parse_body("rules: []\n"), Err(SubscriptionError::NotClash));
        assert!(matches!(parse_body("proxies: ["), Err(SubscriptionError::Yaml(_))));

        let links = "vmess://abc\ntrojan://pw@host:443#name\n";
        assert_eq!(parse_body(links), Err(SubscriptionError::ShareLinks));
        let encoded = base64::engine::general_purpose::STANDARD.encode(links);
        assert_eq!(parse_body(&encoded), Err(SubscriptionError::ShareLinks));
        let unpadded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("ss://YWVz@h:1#n");
        assert!(looks_like_share_links(&unpadded));
        assert!(!looks_like_share_links("hello world"));
        assert!(!looks_like_share_links("https://example.com\nhttps://example.org"));
    }

    #[test]
    fn userinfo() {
        assert!(is_userinfo_header("X-Subscription-Userinfo"));
        let u = parse_userinfo("upload=10; download=2.5e3;total=1073741824 ; expire=; foo=1");
        assert_eq!(u, SubscriptionUsage { upload: 10, download: 2500, total: 1 << 30, expire: 0 });
    }

    #[test]
    fn content_disposition() {
        assert_eq!(
            parse_content_disposition("attachment; filename*=UTF-8''%E6%88%91%E7%9A%84.yaml").as_deref(),
            Some("我的")
        );
        assert_eq!(
            parse_content_disposition(r#"attachment; filename="plain.YML"; filename*=UTF-8''better"#).as_deref(),
            Some("better")
        );
        assert_eq!(parse_content_disposition("attachment; filename=a%20b").as_deref(), Some("a b"));
        assert_eq!(parse_content_disposition("attachment; filename=\".yaml\""), None);
        assert_eq!(parse_content_disposition("inline"), None);
    }

    #[test]
    fn other_headers() {
        assert_eq!(parse_update_interval("24"), Some(1440));
        assert_eq!(parse_update_interval("0.5"), Some(30));
        assert_eq!(parse_update_interval("0"), None);
        assert_eq!(parse_update_interval("x"), None);
        assert_eq!(parse_web_page_url(" https://a.example/ ").as_deref(), Some("https://a.example/"));
        assert_eq!(parse_web_page_url("javascript:alert(1)"), None);
    }

    #[test]
    fn masking() {
        assert_eq!(
            mask_url("https://user:pw@sub.example.com/api/v1/client/subscribe?token=abc123&flag=clash#frag"),
            "https://***@sub.example.com/api/v1/client/subscribe?token=***&flag=***#***"
        );
        assert_eq!(mask_url("https://example.com/link/0123456789abcdefXYZ?x"), "https://example.com/link/***?x");
        assert_eq!(mask_url("https://example.com"), "https://example.com");
    }
}
