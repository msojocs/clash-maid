//! mihomo REST / WebSocket 的数据模型。字段名与 mihomo 的 JSON 一致，未知字段忽略。
//! Go 的 nil slice 会序列化成 `null`，所以列表字段都用 `null_default` 兜底。

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Version {
    pub version: String,
    #[serde(default)]
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelMode {
    #[default]
    Rule,
    Global,
    Direct,
}

impl TunnelMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Global => "global",
            Self::Direct => "direct",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    #[serde(alias = "warn")]
    Warning,
    Error,
    Silent,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Silent => "silent",
        }
    }
}

/// `GET /configs` 中客户端关心的部分
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct ClashConfigs {
    pub port: u16,
    pub socks_port: u16,
    pub redir_port: u16,
    pub tproxy_port: u16,
    pub mixed_port: u16,
    pub allow_lan: bool,
    pub bind_address: String,
    pub mode: TunnelMode,
    pub log_level: LogLevel,
    pub ipv6: bool,
    pub unified_delay: bool,
    pub interface_name: String,
    pub tun: TunInfo,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct TunInfo {
    pub enable: bool,
    pub device: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Traffic {
    pub up: u64,
    pub down: u64,
    #[serde(default)]
    pub up_total: u64,
    #[serde(default)]
    pub down_total: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Memory {
    pub inuse: u64,
    #[serde(default)]
    pub oslimit: u64,
}

/// 代理（节点或代理组）的类型。未列出的协议类型保存在 `Other` 中。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProxyKind {
    Selector,
    UrlTest,
    Fallback,
    LoadBalance,
    Relay,
    Direct,
    Reject,
    RejectDrop,
    Pass,
    Compatible,
    Other(String),
}

impl ProxyKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Selector => "Selector",
            Self::UrlTest => "URLTest",
            Self::Fallback => "Fallback",
            Self::LoadBalance => "LoadBalance",
            Self::Relay => "Relay",
            Self::Direct => "Direct",
            Self::Reject => "Reject",
            Self::RejectDrop => "RejectDrop",
            Self::Pass => "Pass",
            Self::Compatible => "Compatible",
            Self::Other(s) => s,
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "Selector" => Self::Selector,
            "URLTest" => Self::UrlTest,
            "Fallback" => Self::Fallback,
            "LoadBalance" => Self::LoadBalance,
            "Relay" => Self::Relay,
            "Direct" => Self::Direct,
            "Reject" => Self::Reject,
            "RejectDrop" => Self::RejectDrop,
            "Pass" => Self::Pass,
            "Compatible" => Self::Compatible,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn is_group(&self) -> bool {
        matches!(self, Self::Selector | Self::UrlTest | Self::Fallback | Self::LoadBalance | Self::Relay)
    }

    /// 可以手动选择节点的组。URLTest / Fallback 选择后会被“固定”，可用 `unfix` 解除。
    pub fn is_selectable(&self) -> bool {
        matches!(self, Self::Selector | Self::UrlTest | Self::Fallback)
    }

    /// 内置出站（DIRECT、REJECT 等），测速没有意义
    pub fn is_builtin(&self) -> bool {
        match self {
            Self::Direct | Self::Reject | Self::RejectDrop | Self::Pass | Self::Compatible => true,
            Self::Other(s) => matches!(s.as_str(), "PassRule" | "Dns" | "Rematch"),
            _ => false,
        }
    }
}

impl fmt::Display for ProxyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ProxyKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProxyKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Self::parse(&s))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DelayHistory {
    pub time: DateTime<Utc>,
    /// 0 表示失败
    pub delay: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProxyState {
    #[serde(default)]
    pub alive: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub history: Vec<DelayHistory>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Proxy {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProxyKind,
    /// 组当前选中的成员
    #[serde(default, deserialize_with = "empty_as_none")]
    pub now: Option<String>,
    /// 组成员，按配置顺序
    #[serde(default, deserialize_with = "null_default")]
    pub all: Vec<String>,
    /// URLTest / Fallback 被手动固定的成员
    #[serde(default, deserialize_with = "empty_as_none")]
    pub fixed: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub history: Vec<DelayHistory>,
    /// 按测试 URL 区分的延迟记录
    #[serde(default, deserialize_with = "null_default")]
    pub extra: HashMap<String, ProxyState>,
    #[serde(default)]
    pub alive: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default, deserialize_with = "empty_as_none")]
    pub icon: Option<String>,
    #[serde(default, rename = "testUrl", deserialize_with = "empty_as_none")]
    pub test_url: Option<String>,
    #[serde(default)]
    pub udp: bool,
    #[serde(default)]
    pub xudp: bool,
    #[serde(default)]
    pub tfo: bool,
    #[serde(default)]
    pub mptcp: bool,
    #[serde(default)]
    pub smux: bool,
    #[serde(default, rename = "provider-name", deserialize_with = "empty_as_none")]
    pub provider_name: Option<String>,
    #[serde(default, rename = "dialer-proxy", deserialize_with = "empty_as_none")]
    pub dialer_proxy: Option<String>,
}

impl Proxy {
    /// 最近一次延迟；没测过或失败时为 None。指定 `url` 时优先取该 URL 的记录。
    pub fn last_delay(&self, url: Option<&str>) -> Option<u32> {
        let history = url.and_then(|u| self.extra.get(u)).map(|s| &s.history).unwrap_or(&self.history);
        history.last().map(|h| h.delay).filter(|d| *d > 0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Proxies {
    #[serde(default, deserialize_with = "null_default")]
    pub proxies: HashMap<String, Proxy>,
}

/// 单次延迟测试的结果。超时与失败是正常结果，不当作错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delay {
    Ms(u32),
    Timeout,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SubscriptionInfo {
    #[serde(default)]
    pub upload: u64,
    #[serde(default)]
    pub download: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub expire: i64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyProvider {
    pub name: String,
    /// `HTTP` / `File` / `Inline` / `Compatible`
    #[serde(default)]
    pub vehicle_type: String,
    #[serde(default, deserialize_with = "null_default")]
    pub proxies: Vec<Proxy>,
    #[serde(default, deserialize_with = "empty_as_none")]
    pub test_url: Option<String>,
    #[serde(default, deserialize_with = "empty_as_none")]
    pub expected_status: Option<String>,
    #[serde(default, deserialize_with = "time_or_none")]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub subscription_info: Option<SubscriptionInfo>,
}

impl ProxyProvider {
    /// mihomo 为没有 `use` 的组自动生成的 provider，名字与组相同，界面上不展示
    pub fn is_compatible(&self) -> bool {
        self.vehicle_type == "Compatible"
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleProvider {
    pub name: String,
    #[serde(default)]
    pub behavior: String,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub vehicle_type: String,
    #[serde(default)]
    pub rule_count: u64,
    #[serde(default, deserialize_with = "time_or_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub(crate) struct Providers<T> {
    #[serde(default, deserialize_with = "null_default")]
    pub providers: HashMap<String, T>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Rule {
    #[serde(default)]
    pub index: usize,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub payload: String,
    /// 目标出站
    #[serde(default)]
    pub proxy: String,
    /// GEOIP / GEOSITE 的条目数；其他规则为 -1
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub extra: Option<RuleExtra>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RuleExtra {
    pub disabled: bool,
    pub hit_count: u64,
    #[serde(deserialize_with = "time_or_none")]
    pub hit_at: Option<DateTime<Utc>>,
    pub miss_count: u64,
    #[serde(deserialize_with = "time_or_none")]
    pub miss_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct Rules {
    #[serde(default, deserialize_with = "null_default")]
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnMetadata {
    /// `tcp` / `udp`
    pub network: String,
    /// 入站类型：`HTTP`、`Socks5`、`Tun` 等
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "sourceIP")]
    pub source_ip: String,
    #[serde(rename = "destinationIP")]
    pub destination_ip: String,
    #[serde(rename = "sourceGeoIP", deserialize_with = "null_default")]
    pub source_geo_ip: Vec<String>,
    #[serde(rename = "destinationGeoIP", deserialize_with = "null_default")]
    pub destination_geo_ip: Vec<String>,
    #[serde(rename = "sourceIPASN")]
    pub source_ip_asn: String,
    #[serde(rename = "destinationIPASN")]
    pub destination_ip_asn: String,
    #[serde(deserialize_with = "lenient_u16")]
    pub source_port: u16,
    #[serde(deserialize_with = "lenient_u16")]
    pub destination_port: u16,
    #[serde(rename = "inboundIP")]
    pub inbound_ip: String,
    #[serde(deserialize_with = "lenient_u16")]
    pub inbound_port: u16,
    pub inbound_name: String,
    pub inbound_user: String,
    pub host: String,
    pub dns_mode: String,
    pub uid: u32,
    pub process: String,
    pub process_path: String,
    pub special_proxy: String,
    pub special_rules: String,
    pub remote_destination: String,
    pub dscp: u8,
    pub sniff_host: String,
}

impl ConnMetadata {
    /// 用于展示的目标：优先域名，其次 IP
    pub fn target(&self) -> &str {
        if !self.host.is_empty() {
            &self.host
        } else if !self.sniff_host.is_empty() {
            &self.sniff_host
        } else {
            &self.destination_ip
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    #[serde(default)]
    pub metadata: ConnMetadata,
    #[serde(default)]
    pub upload: u64,
    #[serde(default)]
    pub download: u64,
    pub start: DateTime<Utc>,
    /// 出站链，从最终节点到最外层的组
    #[serde(default, deserialize_with = "null_default")]
    pub chains: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub provider_chains: Vec<String>,
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub rule_payload: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnectionsSnapshot {
    pub download_total: u64,
    pub upload_total: u64,
    #[serde(deserialize_with = "null_default")]
    pub connections: Vec<Connection>,
    pub memory: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LogMessage {
    #[serde(rename = "type")]
    pub level: LogLevel,
    pub payload: String,
}

pub(crate) fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

pub(crate) fn empty_as_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.filter(|s| !s.is_empty()))
}

/// Go 的零值时间（0001-01-01）视为没有
pub(crate) fn time_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DateTime<Utc>>, D::Error> {
    let t = Option::<DateTime<Utc>>::deserialize(d)?;
    Ok(t.filter(|t| t.timestamp() > 0))
}

/// mihomo 为兼容旧版本把端口序列化成字符串，这里两种都接受
pub(crate) fn lenient_u16<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Num(u16),
        Str(String),
    }
    match Option::<Port>::deserialize(d)? {
        None => Ok(0),
        Some(Port::Num(n)) => Ok(n),
        Some(Port::Str(s)) if s.is_empty() => Ok(0),
        Some(Port::Str(s)) => s.parse().map_err(serde::de::Error::custom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_group_fields() {
        let json = r#"{
            "name": "🚀 节点选择", "type": "Selector", "now": "香港 01",
            "all": ["香港 01", "DIRECT"], "testUrl": "", "hidden": false, "icon": "",
            "history": null, "extra": {}, "alive": true, "udp": true, "xudp": false,
            "tfo": false, "mptcp": false, "smux": false, "provider-name": "",
            "dialer-proxy": "", "interface": "", "routing-mark": 0, "uot": false,
            "emptyFallback": "COMPATIBLE"
        }"#;
        let p: Proxy = serde_json::from_str(json).unwrap();
        assert_eq!(p.kind, ProxyKind::Selector);
        assert!(p.kind.is_group());
        assert_eq!(p.now.as_deref(), Some("香港 01"));
        assert_eq!(p.all.len(), 2);
        assert!(p.history.is_empty());
        assert_eq!(p.test_url, None);
        assert_eq!(p.icon, None);
        assert_eq!(p.provider_name, None);
    }

    #[test]
    fn proxy_node_history_and_unknown_kind() {
        let json = r#"{
            "name": "n1", "type": "Hysteria2", "alive": true, "udp": true,
            "history": [
                {"time": "2026-11-30T10:00:00.123456789+08:00", "delay": 0},
                {"time": "2026-11-30T10:01:00+08:00", "delay": 87}
            ],
            "extra": {"https://example.com/204": {"alive": false, "history": [
                {"time": "2026-11-30T10:02:00Z", "delay": 0}
            ]}},
            "provider-name": "sub-a"
        }"#;
        let p: Proxy = serde_json::from_str(json).unwrap();
        assert_eq!(p.kind, ProxyKind::Other("Hysteria2".into()));
        assert_eq!(p.kind.to_string(), "Hysteria2");
        assert!(!p.kind.is_group());
        assert_eq!(p.last_delay(None), Some(87));
        assert_eq!(p.last_delay(Some("https://example.com/204")), None);
        assert_eq!(p.last_delay(Some("https://other")), Some(87));
        assert_eq!(p.provider_name.as_deref(), Some("sub-a"));
    }

    #[test]
    fn kind_roundtrip() {
        for s in ["Selector", "URLTest", "Fallback", "LoadBalance", "Relay", "Direct", "Reject", "Vless"] {
            let k: ProxyKind = serde_json::from_value(serde_json::json!(s)).unwrap();
            assert_eq!(serde_json::to_value(&k).unwrap(), serde_json::json!(s));
        }
        assert!(ProxyKind::Other("PassRule".into()).is_builtin());
        assert!(ProxyKind::UrlTest.is_selectable());
        assert!(!ProxyKind::LoadBalance.is_selectable());
    }

    #[test]
    fn connections_snapshot() {
        let json = r#"{
            "downloadTotal": 1000, "uploadTotal": 200, "memory": 0,
            "connections": [{
                "id": "6b1c0a8e-0000-4000-8000-000000000001",
                "metadata": {
                    "network": "tcp", "type": "HTTP", "sourceIP": "127.0.0.1",
                    "destinationIP": "", "sourceGeoIP": null, "destinationGeoIP": null,
                    "sourceIPASN": "", "destinationIPASN": "", "sourcePort": "51234",
                    "destinationPort": "443", "inboundIP": "127.0.0.1", "inboundPort": "7897",
                    "inboundName": "DEFAULT-MIXED", "inboundUser": "", "host": "example.com",
                    "dnsMode": "normal", "uid": 0, "process": "curl", "processPath": "/usr/bin/curl",
                    "specialProxy": "", "specialRules": "", "remoteDestination": "93.184.216.34",
                    "dscp": 0, "sniffHost": ""
                },
                "upload": 517, "download": 4410, "start": "2026-11-30T10:00:00.5+08:00",
                "chains": ["香港 01", "🚀 节点选择"], "providerChains": null,
                "rule": "Match", "rulePayload": ""
            }]
        }"#;
        let s: ConnectionsSnapshot = serde_json::from_str(json).unwrap();
        assert_eq!(s.download_total, 1000);
        let c = &s.connections[0];
        assert_eq!(c.metadata.source_port, 51234);
        assert_eq!(c.metadata.destination_port, 443);
        assert_eq!(c.metadata.target(), "example.com");
        assert!(c.provider_chains.is_empty());
        assert_eq!(c.chains[0], "香港 01");

        let empty: ConnectionsSnapshot =
            serde_json::from_str(r#"{"downloadTotal":0,"uploadTotal":0,"connections":null,"memory":0}"#).unwrap();
        assert!(empty.connections.is_empty());
    }

    #[test]
    fn providers_and_rules() {
        let json = r#"{"providers": {
            "sub-a": {"name": "sub-a", "type": "Proxy", "vehicleType": "HTTP", "proxies": [],
                      "testUrl": "https://example.com/204", "expectedStatus": "*",
                      "updatedAt": "2026-11-30T09:00:00Z",
                      "subscriptionInfo": {"Upload": 1, "Download": 2, "Total": 10, "Expire": 1800000000}},
            "default": {"name": "default", "type": "Proxy", "vehicleType": "Compatible", "proxies": null,
                        "testUrl": "", "expectedStatus": "*", "updatedAt": "0001-01-01T00:00:00Z"}
        }}"#;
        let p: Providers<ProxyProvider> = serde_json::from_str(json).unwrap();
        let a = &p.providers["sub-a"];
        assert_eq!(a.subscription_info.unwrap().total, 10);
        assert!(a.updated_at.is_some());
        let d = &p.providers["default"];
        assert!(d.is_compatible());
        assert_eq!(d.updated_at, None);
        assert_eq!(d.test_url, None);

        let json = r#"{"rules": [
            {"index": 0, "type": "DomainSuffix", "payload": "example.com", "proxy": "DIRECT", "size": -1,
             "extra": {"disabled": false, "hitCount": 3, "hitAt": "2026-11-30T09:00:00Z",
                       "missCount": 0, "missAt": "0001-01-01T00:00:00Z"}},
            {"index": 1, "type": "GeoIP", "payload": "CN", "proxy": "DIRECT", "size": 8000}
        ]}"#;
        let r: Rules = serde_json::from_str(json).unwrap();
        assert_eq!(r.rules.len(), 2);
        let extra = r.rules[0].extra.as_ref().unwrap();
        assert_eq!(extra.hit_count, 3);
        assert_eq!(extra.miss_at, None);
        assert!(r.rules[1].extra.is_none());
    }

    #[test]
    fn configs_and_streams() {
        let json = r#"{"port": 0, "socks-port": 0, "redir-port": 0, "tproxy-port": 0, "mixed-port": 7897,
            "tun": {"enable": true, "device": "Meta", "stack": "Mixed"}, "allow-lan": false,
            "bind-address": "*", "mode": "rule", "log-level": "warning", "ipv6": true,
            "unified-delay": true, "interface-name": "", "authentication": null}"#;
        let c: ClashConfigs = serde_json::from_str(json).unwrap();
        assert_eq!(c.mixed_port, 7897);
        assert_eq!(c.mode, TunnelMode::Rule);
        assert_eq!(c.log_level, LogLevel::Warning);
        assert!(c.tun.enable);

        let t: Traffic = serde_json::from_str(r#"{"up":10,"down":20,"upTotal":30,"downTotal":40}"#).unwrap();
        assert_eq!(t, Traffic { up: 10, down: 20, up_total: 30, down_total: 40 });
        let m: Memory = serde_json::from_str(r#"{"inuse":1024,"oslimit":0}"#).unwrap();
        assert_eq!(m.inuse, 1024);
        let l: LogMessage = serde_json::from_str(r#"{"type":"warning","payload":"x"}"#).unwrap();
        assert_eq!(l.level, LogLevel::Warning);
        let l: LogLevel = serde_json::from_str(r#""warn""#).unwrap();
        assert_eq!(l, LogLevel::Warning);
        assert!(LogLevel::Debug < LogLevel::Error);
    }
}
