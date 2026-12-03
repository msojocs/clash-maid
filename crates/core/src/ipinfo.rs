//! 主页“IP 信息”卡片（docs/06-ui.md §4）：经内核的代理端口查询出口 IP 和它的位置。
//!
//! 依次尝试几个不需要密钥的公共查询服务，用第一个成功的结果；一次只问一个服务。

use std::net::IpAddr;
use std::time::Duration;

use reqwest::header::USER_AGENT;
use serde_json::Value;

use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::download::describe;

/// 出口 IP 和它的位置，服务没有提供的字段为空
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpInfo {
    pub ip: IpAddr,
    pub country: Option<String>,
    /// 两个字母的国家代码，大写
    pub country_code: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    /// 运营商或组织
    pub isp: Option<String>,
    pub asn: Option<u32>,
    /// 自治系统的名字
    pub as_name: Option<String>,
    /// 时区，例如 `Asia/Tokyo`
    pub timezone: Option<String>,
    /// 提供数据的服务
    pub source: &'static str,
}

impl IpInfo {
    fn new(ip: IpAddr) -> Self {
        Self {
            ip,
            country: None,
            country_code: None,
            region: None,
            city: None,
            isp: None,
            asn: None,
            as_name: None,
            timezone: None,
            source: "",
        }
    }
}

pub(crate) struct Service {
    pub name: &'static str,
    pub url: &'static str,
    /// 响应不是预期的格式或服务报告失败时为 `None`
    pub parse: fn(&Value) -> Option<IpInfo>,
}

pub(crate) const SERVICES: &[Service] = &[
    Service { name: "api.ip.sb", url: "https://api.ip.sb/geoip", parse: ip_sb },
    Service { name: "ipwho.is", url: "https://ipwho.is/", parse: ipwho_is },
    Service { name: "get.geojs.io", url: "https://get.geojs.io/v1/ip/geo.json", parse: geojs },
    Service { name: "ipinfo.io", url: "https://ipinfo.io/json", parse: ipinfo_io },
];

/// 每个服务的超时
const TIMEOUT: Duration = Duration::from_secs(8);

const AGENT: &str = concat!("clash-master/", env!("CARGO_PKG_VERSION"));

/// 都失败时返回 `Network`，详情里是每个服务的错误
pub(crate) async fn lookup(client: &reqwest::Client, services: &[Service]) -> Result<IpInfo> {
    let mut errors = Vec::new();
    for service in services {
        match query(client, service).await {
            Ok(info) => return Ok(info),
            Err(e) => {
                tracing::debug!(service = service.name, "IP lookup failed: {e}");
                errors.push(format!("{}: {e}", service.name));
            }
        }
    }
    Err(CoreError::new(ErrorKind::Network, errors.join("; ")))
}

async fn query(client: &reqwest::Client, service: &Service) -> Result<IpInfo, String> {
    let response = client.get(service.url).header(USER_AGENT, AGENT).timeout(TIMEOUT).send().await.map_err(failure)?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let body = response.bytes().await.map_err(failure)?;
    let value: Value = serde_json::from_slice(&body).map_err(|_| "the response is not JSON".to_owned())?;
    let mut info = (service.parse)(&value).ok_or("unexpected response")?;
    info.source = service.name;
    Ok(info)
}

fn failure(e: reqwest::Error) -> String {
    if e.is_timeout() { "timed out".to_owned() } else { describe(e) }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn address(v: &Value, key: &str) -> Option<IpAddr> {
    v.get(key)?.as_str()?.trim().parse().ok()
}

fn country_code(v: &Value, key: &str) -> Option<String> {
    text(v, key).filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic())).map(|c| c.to_ascii_uppercase())
}

/// 数字，或者 `AS13335` 这样的字符串
fn asn(v: Option<&Value>) -> Option<u32> {
    match v? {
        Value::Number(n) => n.as_u64()?.try_into().ok(),
        Value::String(s) => {
            let s = s.trim();
            s.get(..2).filter(|p| p.eq_ignore_ascii_case("as")).map_or(s, |_| &s[2..]).parse().ok()
        }
        _ => None,
    }
}

/// `AS13335 Cloudflare, Inc.` 分成号码和名字
fn split_as(org: &str) -> (Option<u32>, Option<String>) {
    let org = org.trim();
    let (first, rest) = org.split_once(' ').unwrap_or((org, ""));
    let number = first.get(..2).filter(|p| p.eq_ignore_ascii_case("as")).and_then(|_| first[2..].parse().ok());
    let name = if number.is_some() { rest.trim() } else { org };
    (number, Some(name).filter(|s| !s.is_empty()).map(str::to_owned))
}

/// api.ip.sb
fn ip_sb(v: &Value) -> Option<IpInfo> {
    Some(IpInfo {
        country: text(v, "country"),
        country_code: country_code(v, "country_code"),
        region: text(v, "region"),
        city: text(v, "city"),
        isp: text(v, "isp").or_else(|| text(v, "organization")),
        asn: asn(v.get("asn")),
        as_name: text(v, "asn_organization"),
        timezone: text(v, "timezone"),
        ..IpInfo::new(address(v, "ip")?)
    })
}

/// ipwho.is：失败时 `success` 为 false，原因在 `message`
fn ipwho_is(v: &Value) -> Option<IpInfo> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let connection = v.get("connection").unwrap_or(&Value::Null);
    Some(IpInfo {
        country: text(v, "country"),
        country_code: country_code(v, "country_code"),
        region: text(v, "region"),
        city: text(v, "city"),
        isp: text(connection, "isp").or_else(|| text(connection, "org")),
        asn: asn(connection.get("asn")),
        as_name: text(connection, "org"),
        timezone: v.get("timezone").and_then(|tz| text(tz, "id")),
        ..IpInfo::new(address(v, "ip")?)
    })
}

/// get.geojs.io：`organization` 是 `AS号 名字`，`organization_name` 只有名字
fn geojs(v: &Value) -> Option<IpInfo> {
    let (number, name) = text(v, "organization").map(|org| split_as(&org)).unwrap_or_default();
    let name = text(v, "organization_name").or(name);
    Some(IpInfo {
        country: text(v, "country"),
        country_code: country_code(v, "country_code"),
        region: text(v, "region"),
        city: text(v, "city"),
        isp: name.clone(),
        asn: asn(v.get("asn")).or(number),
        as_name: name,
        timezone: text(v, "timezone"),
        ..IpInfo::new(address(v, "ip")?)
    })
}

/// ipinfo.io：`country` 只有国家代码，`org` 是 `AS号 名字`
fn ipinfo_io(v: &Value) -> Option<IpInfo> {
    let (number, name) = text(v, "org").map(|org| split_as(&org)).unwrap_or_default();
    Some(IpInfo {
        country_code: country_code(v, "country"),
        region: text(v, "region"),
        city: text(v, "city"),
        isp: name.clone(),
        asn: number,
        as_name: name,
        timezone: text(v, "timezone"),
        ..IpInfo::new(address(v, "ip")?)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::profiles::download::tests::{response, serve};

    #[test]
    fn reads_each_service() {
        let info = ip_sb(&json!({
            "ip": "203.0.113.7", "country": "Example Land", "country_code": "el", "region": "North",
            "city": "Sample City", "isp": "Example ISP", "organization": "Example Org",
            "asn": 64500, "asn_organization": "Example Networks", "timezone": "Etc/UTC", "latitude": 1.5,
        }))
        .unwrap();
        assert_eq!(info.ip.to_string(), "203.0.113.7");
        assert_eq!(info.country.as_deref(), Some("Example Land"));
        assert_eq!(info.country_code.as_deref(), Some("EL"));
        assert_eq!((info.region.as_deref(), info.city.as_deref()), (Some("North"), Some("Sample City")));
        assert_eq!(info.isp.as_deref(), Some("Example ISP"));
        assert_eq!((info.asn, info.as_name.as_deref()), (Some(64500), Some("Example Networks")));
        assert_eq!(info.timezone.as_deref(), Some("Etc/UTC"));

        let info = ipwho_is(&json!({
            "ip": "2001:db8::1", "success": true, "country": "Example Land", "country_code": "EL",
            "region": "", "city": " Sample City ",
            "connection": {"asn": 64501, "org": "Example Networks", "isp": "Example ISP"},
            "timezone": {"id": "Etc/UTC", "utc": "+00:00"},
        }))
        .unwrap();
        assert!(info.ip.is_ipv6());
        // 空字符串当作没有
        assert_eq!((info.region, info.city.as_deref()), (None, Some("Sample City")));
        assert_eq!((info.isp.as_deref(), info.asn), (Some("Example ISP"), Some(64501)));
        assert_eq!(info.timezone.as_deref(), Some("Etc/UTC"));
        assert!(ipwho_is(&json!({"ip": "203.0.113.7", "success": false, "message": "limit reached"})).is_none());

        let info = geojs(&json!({
            "ip": "203.0.113.8", "country": "Example Land", "country_code": "EL", "city": "Sample City",
            "asn": 64502, "organization": "AS64502 Example Networks", "organization_name": "Example Networks",
            "timezone": "Etc/UTC", "latitude": "1.5",
        }))
        .unwrap();
        assert_eq!((info.asn, info.as_name.as_deref()), (Some(64502), Some("Example Networks")));
        assert_eq!(info.isp.as_deref(), Some("Example Networks"));

        let info = ipinfo_io(&json!({
            "ip": "203.0.113.9", "city": "Sample City", "region": "North", "country": "EL",
            "org": "AS64503 Example Networks", "timezone": "Etc/UTC",
        }))
        .unwrap();
        assert_eq!((info.country, info.country_code.as_deref()), (None, Some("EL")));
        assert_eq!((info.asn, info.as_name.as_deref()), (Some(64503), Some("Example Networks")));

        // 没有 IP 或 IP 无效的响应不能用
        assert!(ip_sb(&json!({"country": "Example Land"})).is_none());
        assert!(ip_sb(&json!({"ip": "not an address"})).is_none());
        assert!(ipinfo_io(&json!({"status": 429, "error": {"title": "Rate limit exceeded"}})).is_none());
    }

    #[test]
    fn splits_as_numbers() {
        assert_eq!(asn(Some(&json!(64500))), Some(64500));
        assert_eq!(asn(Some(&json!("AS64500"))), Some(64500));
        assert_eq!(asn(Some(&json!("as64500"))), Some(64500));
        assert_eq!(asn(Some(&json!("64500"))), Some(64500));
        assert_eq!(asn(Some(&json!("Example"))), None);
        assert_eq!(asn(Some(&json!(-1))), None);
        assert_eq!(split_as("AS64500 Example Networks"), (Some(64500), Some("Example Networks".into())));
        assert_eq!(split_as("AS64500"), (Some(64500), None));
        assert_eq!(split_as("Example Networks"), (None, Some("Example Networks".into())));
        assert_eq!(split_as("AS Example"), (None, Some("AS Example".into())));
        assert_eq!(split_as(""), (None, None));
    }

    #[tokio::test]
    async fn falls_back_to_the_next_service() {
        let (addr, seen) = serve(|head| {
            if head.starts_with("GET http://limited.test/") {
                response("429 Too Many Requests", &[], b"{}")
            } else if head.starts_with("GET http://broken.test/") {
                response("200 OK", &[("content-type", "text/html")], b"<html></html>")
            } else if head.starts_with("GET http://refused.test/") {
                response("200 OK", &[], br#"{"ip": "203.0.113.7", "success": false}"#)
            } else {
                response("200 OK", &[], br#"{"ip": "203.0.113.7", "country_code": "EL"}"#)
            }
        })
        .await;
        let client = crate::sites::client(&crate::profiles::download::CoreProxy {
            host: addr.ip(),
            port: addr.port(),
            auth: None,
        })
        .unwrap();
        let services = [
            Service { name: "limited", url: "http://limited.test/", parse: ip_sb },
            Service { name: "broken", url: "http://broken.test/", parse: ip_sb },
            Service { name: "refused", url: "http://refused.test/", parse: ipwho_is },
            Service { name: "good", url: "http://good.test/json", parse: ip_sb },
            Service { name: "unused", url: "http://unused.test/", parse: ip_sb },
        ];
        let info = lookup(&client, &services).await.unwrap();
        assert_eq!((info.ip.to_string().as_str(), info.source), ("203.0.113.7", "good"));
        assert_eq!(info.country_code.as_deref(), Some("EL"));
        {
            let seen = seen.lock();
            assert_eq!(seen.len(), 4);
            assert!(seen[3].starts_with("GET http://good.test/json HTTP/1.1\r\n"), "{}", seen[3]);
            assert!(seen[3].to_ascii_lowercase().contains(&format!("user-agent: {AGENT}\r\n")), "{}", seen[3]);
        }

        let e = lookup(&client, &services[..3]).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Network);
        assert!(e.detail.contains("limited: HTTP 429"), "{}", e.detail);
        assert!(e.detail.contains("broken: the response is not JSON"), "{}", e.detail);
        assert!(e.detail.contains("refused: unexpected response"), "{}", e.detail);
    }
}
