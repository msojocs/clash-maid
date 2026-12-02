//! 分享链接解析（docs/05-profiles.md §7.3）：把各协议的分享链接转成 mihomo 的 proxy。
//! 依据各协议通行的链接格式和 mihomo 的节点字段编写；不认识的参数忽略，字段是否合法交给内核校验。

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde_json::Value as Json;
use serde_yaml_ng::{Mapping, Value};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShareUriError {
    #[error("unsupported link type `{0}`")]
    Scheme(String),
    #[error("not a share link")]
    NotLink,
    #[error("missing {0}")]
    Missing(&'static str),
    #[error("invalid port `{0}`")]
    Port(String),
    #[error("invalid {0}")]
    Invalid(&'static str),
}

type Result<T> = std::result::Result<T, ShareUriError>;

/// 支持的链接类型
const SCHEMES: &[&str] = &[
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
    "socks5",
    "socks",
    "socks5h",
    "http",
    "https",
];

/// 看起来是支持的分享链接，用来区分粘贴的是链接还是 YAML
pub fn is_link(text: &str) -> bool {
    let scheme = text.trim().split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    scheme.is_some_and(|s| SCHEMES.contains(&s.as_str()))
}

/// 解析一条链接
pub fn parse(link: &str) -> Result<Mapping> {
    let link = link.trim();
    let (scheme, rest) = link.split_once("://").ok_or(ShareUriError::NotLink)?;
    match scheme.to_ascii_lowercase().as_str() {
        "ss" => ss(rest),
        "ssr" => ssr(rest),
        "vmess" => vmess(rest),
        "vless" => vless(&Uri::parse(rest)?),
        "trojan" => trojan(&Uri::parse(rest)?),
        "hysteria" => hysteria(&Uri::parse(rest)?),
        "hysteria2" | "hy2" => hysteria2(&Uri::parse(rest)?),
        "tuic" => tuic(&Uri::parse(rest)?),
        "wireguard" | "wg" => wireguard(&Uri::parse(rest)?),
        "anytls" => anytls(&Uri::parse(rest)?),
        "socks5" | "socks" | "socks5h" => socks(&Uri::parse(rest)?),
        "http" => http(&Uri::parse(rest)?, false),
        "https" => http(&Uri::parse(rest)?, true),
        other => Err(ShareUriError::Scheme(other.to_owned())),
    }
}

/// 每行一条，跳过空行
pub fn parse_lines(text: &str) -> Vec<Result<Mapping>> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(parse).collect()
}

/// 按顺序写入字段的 proxy，空的可选字段不写
struct Proxy(Mapping);

impl Proxy {
    fn new(kind: &str, name: String, server: &str, port: u16) -> Self {
        let mut map = Mapping::new();
        map.insert("name".into(), name.into());
        map.insert("type".into(), kind.into());
        map.insert("server".into(), server.into());
        map.insert("port".into(), port.into());
        Self(map)
    }

    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.into(), value.into());
    }

    fn opt(&mut self, key: &str, value: Option<impl Into<Value>>) {
        if let Some(value) = value {
            self.set(key, value);
        }
    }

    fn flag(&mut self, key: &str, on: bool) {
        if on {
            self.set(key, true);
        }
    }

    /// 逗号分隔的列表，例如 alpn
    fn list(&mut self, key: &str, value: Option<&str>) {
        if let Some(value) = value {
            let items: Vec<Value> =
                value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(Value::from).collect();
            if !items.is_empty() {
                self.set(key, items);
            }
        }
    }
}

fn mapping<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Mapping(pairs.into_iter().map(|(k, v)| (Value::from(k), v)).collect())
}

/// `userinfo@host:port/path?query#name` 拆开后的各部分，都已做百分号解码
struct Uri {
    user: Option<String>,
    host: String,
    /// 原样保留：hysteria2 的端口可以是范围
    port: Option<String>,
    query: Vec<(String, String)>,
    name: Option<String>,
}

impl Uri {
    fn parse(rest: &str) -> Result<Self> {
        let (rest, name) = match rest.split_once('#') {
            Some((rest, name)) => (rest, Some(decode(name)).filter(|n| !n.trim().is_empty())),
            None => (rest, None),
        };
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let query = query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (decode(k), decode(v))
            })
            .collect();
        // userinfo 可能是带 `/` 的 base64，所以先找 `@`
        let (user, rest) = match rest.rfind('@') {
            Some(at) => (Some(decode(&rest[..at])), &rest[at + 1..]),
            None => (None, rest),
        };
        let authority = rest.split('/').next().unwrap_or_default();
        let (host, port) = split_host_port(authority);
        if host.is_empty() {
            return Err(ShareUriError::Missing("server"));
        }
        Ok(Self {
            user: user.filter(|u| !u.is_empty()),
            host: decode(host),
            port: port.map(str::to_owned),
            query,
            name,
        })
    }

    /// 第一个有值的参数，参数名不区分大小写
    fn get(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|key| {
            self.query.iter().find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.is_empty()).map(|(_, v)| v.as_str())
        })
    }

    fn flag(&self, keys: &[&str]) -> bool {
        self.get(keys).is_some_and(is_true)
    }

    fn port(&self) -> Result<u16> {
        let port = self.port.as_deref().ok_or(ShareUriError::Missing("port"))?;
        port.parse().map_err(|_| ShareUriError::Port(port.to_owned()))
    }

    fn user(&self, what: &'static str) -> Result<&str> {
        self.user.as_deref().ok_or(ShareUriError::Missing(what))
    }

    fn proxy(&self, kind: &str) -> Result<Proxy> {
        let port = self.port()?;
        Ok(Proxy::new(kind, self.name_or(port), &self.host, port))
    }

    fn name_or(&self, port: u16) -> String {
        self.name.clone().unwrap_or_else(|| default_name(&self.host, port))
    }
}

fn default_name(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// IPv6 地址要放在方括号里；不带方括号又有多个冒号的整体当作地址
fn split_host_port(text: &str) -> (&str, Option<&str>) {
    if let Some(rest) = text.strip_prefix('[')
        && let Some((host, rest)) = rest.split_once(']')
    {
        return (host, rest.strip_prefix(':').filter(|p| !p.is_empty()));
    }
    match text.split_once(':') {
        Some((host, port)) if !port.contains(':') => (host, Some(port).filter(|p| !p.is_empty())),
        _ => (text, None),
    }
}

fn is_true(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// 百分号解码，不把 `+` 当作空格：密码和公钥中常有 `+`
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) =
                (bytes.get(i + 1).and_then(|b| hex(*b)), bytes.get(i + 2).and_then(|b| hex(*b)))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 标准或 URL 安全的字母表都可以，填充可有可无
fn base64(text: &str) -> Option<String> {
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let text: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    let bytes = ENGINE.decode(text.trim_end_matches('=')).ok()?;
    String::from_utf8(bytes).ok()
}

/// 数字能解析就写数字，例如带宽
fn number_or_text(value: &str) -> Value {
    value.parse::<u64>().map(Value::from).unwrap_or_else(|_| value.into())
}

/// `ss://base64(method:password)@host:port/?plugin=...#name`；方法和密码也可以是明文（2022 系列常见），
/// 旧格式整体 base64：`ss://base64(method:password@host:port)#name`
fn ss(rest: &str) -> Result<Mapping> {
    let body = rest.split(['#', '?']).next().unwrap_or_default();
    let uri = if body.contains('@') {
        Uri::parse(rest)?
    } else {
        let decoded = base64(body.trim_end_matches('/')).ok_or(ShareUriError::Invalid("base64"))?;
        Uri::parse(&format!("{decoded}{}", &rest[body.len()..]))?
    };
    let user = uri.user("method and password")?;
    let plain =
        if user.contains(':') { user.to_owned() } else { base64(user).ok_or(ShareUriError::Invalid("base64"))? };
    let (cipher, password) = plain.split_once(':').ok_or(ShareUriError::Missing("password"))?;
    let mut p = uri.proxy("ss")?;
    p.set("cipher", cipher);
    p.set("password", password);
    p.set("udp", true);
    p.flag("udp-over-tcp", uri.flag(&["uot", "udp-over-tcp"]));
    if let Some(plugin) = uri.get(&["plugin"]) {
        ss_plugin(&mut p, plugin);
    }
    Ok(p.0)
}

/// `name;key=value;flag`
fn ss_plugin(p: &mut Proxy, text: &str) {
    let mut parts = text.split(';');
    let name = parts.next().unwrap_or_default().trim();
    let opts: Vec<(&str, &str)> = parts.map(|s| s.split_once('=').unwrap_or((s, ""))).collect();
    let get = |key: &str| opts.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).filter(|v| !v.is_empty());
    let has = |key: &str| opts.iter().any(|(k, v)| *k == key && (v.is_empty() || is_true(v)));
    let (plugin, opts) = match name {
        "obfs-local" | "simple-obfs" | "obfs" => {
            let mut opts = Mapping::new();
            opts.insert("mode".into(), get("obfs").unwrap_or("http").into());
            if let Some(host) = get("obfs-host") {
                opts.insert("host".into(), host.into());
            }
            ("obfs", opts)
        }
        "v2ray-plugin" => {
            let mut opts = Mapping::new();
            opts.insert("mode".into(), get("mode").unwrap_or("websocket").into());
            opts.insert("tls".into(), has("tls").into());
            for key in ["host", "path"] {
                if let Some(value) = get(key) {
                    opts.insert(key.into(), value.into());
                }
            }
            if has("mux") {
                opts.insert("mux".into(), true.into());
            }
            ("v2ray-plugin", opts)
        }
        "shadow-tls" => {
            let mut opts = Mapping::new();
            for key in ["host", "password"] {
                if let Some(value) = get(key) {
                    opts.insert(key.into(), value.into());
                }
            }
            if let Some(version) = get("version") {
                opts.insert("version".into(), number_or_text(version));
            }
            ("shadow-tls", opts)
        }
        _ => {
            let opts = opts.iter().map(|(k, v)| (Value::from(*k), Value::from(*v))).collect();
            (name, opts)
        }
    };
    p.set("plugin", plugin);
    if !opts.is_empty() {
        p.set("plugin-opts", opts);
    }
}

/// `ssr://base64(host:port:protocol:method:obfs:base64(password)/?obfsparam=..&protoparam=..&remarks=..)`，
/// 参数值也是 base64
fn ssr(rest: &str) -> Result<Mapping> {
    let decoded = base64(rest.trim().trim_end_matches('/')).ok_or(ShareUriError::Invalid("base64"))?;
    let (main, params) = decoded.split_once('?').unwrap_or((&decoded, ""));
    let main = main.trim_end_matches('/');
    // 地址可能是 IPv6，从右往左拆
    let fields: Vec<&str> = main.rsplitn(6, ':').collect();
    let [password, obfs, cipher, protocol, port, host] = fields[..] else {
        return Err(ShareUriError::Invalid("ssr link"));
    };
    let required = [(host, "server"), (port, "port"), (protocol, "protocol"), (cipher, "cipher"), (obfs, "obfs")];
    if let Some((_, what)) = required.iter().find(|(value, _)| value.is_empty()) {
        return Err(ShareUriError::Missing(what));
    }
    let port: u16 = port.parse().map_err(|_| ShareUriError::Port(port.to_owned()))?;
    let password = base64(password).ok_or(ShareUriError::Invalid("password"))?;
    let param = |key: &str| {
        params
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| base64(v))
            .filter(|v| !v.is_empty())
    };
    let name = param("remarks").unwrap_or_else(|| default_name(host, port));
    let mut p = Proxy::new("ssr", name, host, port);
    p.set("cipher", cipher);
    p.set("password", password);
    p.set("protocol", protocol);
    p.set("obfs", obfs);
    p.opt("protocol-param", param("protoparam"));
    p.opt("obfs-param", param("obfsparam"));
    p.set("udp", true);
    Ok(p.0)
}

/// 常见的是 `vmess://base64(json)`，也有与 vless 相同的 URL 写法
fn vmess(rest: &str) -> Result<Mapping> {
    let body = rest.split('#').next().unwrap_or_default();
    let json = base64(body).and_then(|text| serde_json::from_str::<Json>(&text).ok()).filter(Json::is_object);
    match json {
        Some(json) => vmess_json(&json),
        None if body.contains('@') => {
            let uri = Uri::parse(rest)?;
            let mut p = uri.proxy("vmess")?;
            p.set("uuid", uri.user("uuid")?);
            p.set("alterId", uri.get(&["alterId", "aid"]).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0));
            p.set("cipher", uri.get(&["encryption", "scy", "cipher"]).unwrap_or("auto"));
            p.set("udp", true);
            let security = uri.get(&["security"]).unwrap_or_default();
            p.flag("tls", matches!(security, "tls" | "reality"));
            uri_tls(&mut p, &uri, "servername");
            uri_transport(&mut p, &uri);
            Ok(p.0)
        }
        None => Err(ShareUriError::Invalid("vmess link")),
    }
}

fn vmess_json(json: &Json) -> Result<Mapping> {
    // 字段可能是字符串也可能是数字
    let text = |key: &str| match json.get(key) {
        Some(Json::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Json::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let server = text("add").ok_or(ShareUriError::Missing("server"))?;
    let port = text("port").ok_or(ShareUriError::Missing("port"))?;
    let port: u16 = port.parse().map_err(|_| ShareUriError::Port(port))?;
    let uuid = text("id").ok_or(ShareUriError::Missing("uuid"))?;
    let name = text("ps").unwrap_or_else(|| default_name(&server, port));
    let mut p = Proxy::new("vmess", name, &server, port);
    p.set("uuid", uuid);
    p.set("alterId", text("aid").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0));
    p.set("cipher", text("scy").unwrap_or_else(|| "auto".into()));
    p.set("udp", true);
    let host = text("host");
    if text("tls").as_deref() == Some("tls") {
        p.set("tls", true);
        // 没有单独写 sni 时，客户端通常用伪装域名
        p.opt("servername", text("sni").or_else(|| host.clone()));
        p.list("alpn", text("alpn").as_deref());
        p.opt("client-fingerprint", text("fp"));
        p.flag("skip-cert-verify", text("allowInsecure").as_deref().is_some_and(is_true));
    }
    let network = text("net").unwrap_or_default();
    let path = text("path");
    // grpc 的服务名写在 path 中
    let service = if network == "grpc" { path.as_deref() } else { None };
    transport(&mut p, &network, host.as_deref(), path.as_deref(), service, text("type").as_deref());
    Ok(p.0)
}

/// vless / vmess / trojan 共用的 TLS 参数；trojan 的 SNI 字段叫 `sni`，其他叫 `servername`
fn uri_tls(p: &mut Proxy, uri: &Uri, sni_key: &str) {
    p.opt(sni_key, uri.get(&["sni", "peer", "servername"]));
    p.list("alpn", uri.get(&["alpn"]));
    p.opt("client-fingerprint", uri.get(&["fp", "fingerprint"]));
    p.flag("skip-cert-verify", uri.flag(&["allowInsecure", "insecure", "skip-cert-verify"]));
    if let Some(key) = uri.get(&["pbk", "publicKey"]) {
        let mut opts = Mapping::new();
        opts.insert("public-key".into(), key.into());
        if let Some(id) = uri.get(&["sid", "shortId"]) {
            opts.insert("short-id".into(), id.into());
        }
        p.set("reality-opts", opts);
    }
}

fn uri_transport(p: &mut Proxy, uri: &Uri) {
    let network = uri.get(&["type", "network", "net"]).unwrap_or_default();
    let service = uri.get(&["serviceName", "service-name"]);
    transport(p, network, uri.get(&["host"]), uri.get(&["path"]), service, uri.get(&["headerType"]));
}

/// 传输层。tcp 是默认值，不写；mihomo 不支持的类型原样写入，由内核报错。
fn transport(
    p: &mut Proxy,
    network: &str,
    host: Option<&str>,
    path: Option<&str>,
    service: Option<&str>,
    header_type: Option<&str>,
) {
    let network = network.to_ascii_lowercase();
    match network.as_str() {
        "" | "tcp" if header_type == Some("http") => {
            p.set("network", "http");
            let mut opts = Mapping::new();
            opts.insert("path".into(), vec![path.unwrap_or("/")].into());
            if let Some(host) = host {
                opts.insert("headers".into(), mapping([("Host", vec![host].into())]));
            }
            p.set("http-opts", opts);
        }
        "" | "tcp" => {}
        "ws" | "httpupgrade" => {
            p.set("network", "ws");
            let mut opts = Mapping::new();
            opts.insert("path".into(), path.unwrap_or("/").into());
            if let Some(host) = host {
                opts.insert("headers".into(), mapping([("Host", host.into())]));
            }
            if network == "httpupgrade" {
                opts.insert("v2ray-http-upgrade".into(), true.into());
            }
            p.set("ws-opts", opts);
        }
        // xray 的 http 传输就是 h2
        "h2" | "http" => {
            p.set("network", "h2");
            let mut opts = Mapping::new();
            if let Some(host) = host {
                let hosts: Vec<Value> = host.split(',').map(|h| Value::from(h.trim())).collect();
                opts.insert("host".into(), hosts.into());
            }
            opts.insert("path".into(), path.unwrap_or("/").into());
            p.set("h2-opts", opts);
        }
        "grpc" => {
            p.set("network", "grpc");
            if let Some(service) = service {
                p.set("grpc-opts", mapping([("grpc-service-name", service.into())]));
            }
        }
        other => p.set("network", other),
    }
}

/// `vless://uuid@host:port?security=tls|reality&type=ws&...#name`
fn vless(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("vless")?;
    p.set("uuid", uri.user("uuid")?);
    p.opt("flow", uri.get(&["flow"]));
    p.set("udp", true);
    p.opt("packet-encoding", uri.get(&["packetEncoding", "packet-encoding"]));
    let security = uri.get(&["security"]).unwrap_or_default();
    p.flag("tls", matches!(security, "tls" | "reality" | "xtls"));
    uri_tls(&mut p, uri, "servername");
    uri_transport(&mut p, uri);
    Ok(p.0)
}

/// `trojan://password@host:port?sni=..&type=ws#name`，总是 TLS
fn trojan(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("trojan")?;
    p.set("password", uri.user("password")?);
    p.set("udp", true);
    uri_tls(&mut p, uri, "sni");
    uri_transport(&mut p, uri);
    Ok(p.0)
}

/// `hysteria://host:port?protocol=udp&auth=..&peer=..&upmbps=..&downmbps=..&obfsParam=..#name`
fn hysteria(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("hysteria")?;
    p.opt("auth-str", uri.get(&["auth", "auth-str", "auth_str"]));
    p.opt("protocol", uri.get(&["protocol"]));
    p.opt("up", uri.get(&["upmbps", "up"]).map(number_or_text));
    p.opt("down", uri.get(&["downmbps", "down"]).map(number_or_text));
    p.opt("obfs", uri.get(&["obfsParam", "obfs-param"]));
    p.opt("sni", uri.get(&["peer", "sni"]));
    p.list("alpn", uri.get(&["alpn"]));
    p.flag("skip-cert-verify", uri.flag(&["insecure", "allowInsecure"]));
    Ok(p.0)
}

/// `hysteria2://auth@host:port?sni=..&obfs=salamander&obfs-password=..#name`；端口可以是 `443,8000-9000`，省略时为 443
fn hysteria2(uri: &Uri) -> Result<Mapping> {
    let ports = uri.port.as_deref().filter(|p| p.contains([',', '-']));
    let mut p = match ports {
        Some(ports) => {
            let first = ports.split([',', '-']).next().unwrap_or_default();
            let port = first.parse().map_err(|_| ShareUriError::Port(ports.to_owned()))?;
            let mut p = Proxy::new("hysteria2", uri.name_or(port), &uri.host, port);
            p.set("ports", ports);
            p
        }
        None if uri.port.is_none() => Proxy::new("hysteria2", uri.name_or(443), &uri.host, 443),
        None => uri.proxy("hysteria2")?,
    };
    p.opt("password", uri.user.as_deref());
    if ports.is_none() {
        p.opt("ports", uri.get(&["mport"]));
    }
    p.opt("obfs", uri.get(&["obfs"]).filter(|o| *o != "none"));
    p.opt("obfs-password", uri.get(&["obfs-password"]));
    p.opt("sni", uri.get(&["sni", "peer"]));
    p.list("alpn", uri.get(&["alpn"]));
    p.opt("fingerprint", uri.get(&["pinSHA256"]));
    p.flag("skip-cert-verify", uri.flag(&["insecure", "allowInsecure"]));
    Ok(p.0)
}

/// v5：`tuic://uuid:password@host:port?congestion_control=bbr&...#name`；v4 只有 token
fn tuic(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("tuic")?;
    let user = uri.user("uuid and password")?;
    match user.split_once(':') {
        Some((uuid, password)) => {
            p.set("uuid", uuid);
            p.set("password", password);
        }
        None => p.set("token", user),
    }
    p.opt("congestion-controller", uri.get(&["congestion_control", "congestion-control", "congestion-controller"]));
    p.opt("udp-relay-mode", uri.get(&["udp_relay_mode", "udp-relay-mode"]));
    p.list("alpn", uri.get(&["alpn"]));
    p.opt("sni", uri.get(&["sni", "peer"]));
    p.flag("disable-sni", uri.flag(&["disable_sni", "disable-sni"]));
    p.flag("reduce-rtt", uri.flag(&["reduce_rtt", "reduce-rtt"]));
    p.flag("skip-cert-verify", uri.flag(&["allow_insecure", "allowInsecure", "insecure"]));
    p.set("udp", true);
    Ok(p.0)
}

/// `wireguard://privatekey@host:port?publickey=..&address=10.0.0.2/32,fd00::2/128&reserved=1,2,3&mtu=1420#name`
fn wireguard(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("wireguard")?;
    p.set("private-key", uri.user("private key")?);
    let public_key = uri.get(&["publickey", "public-key", "publicKey"]).ok_or(ShareUriError::Missing("public key"))?;
    p.set("public-key", public_key);
    p.opt("pre-shared-key", uri.get(&["presharedkey", "pre-shared-key", "psk"]));
    // 地址带前缀长度时去掉，IPv4 和 IPv6 各取第一个
    let addresses = uri.get(&["address", "ip"]).unwrap_or_default();
    let addresses: Vec<&str> = addresses
        .split(',')
        .map(|a| a.trim().split('/').next().unwrap_or_default())
        .filter(|a| !a.is_empty())
        .collect();
    p.opt("ip", addresses.iter().find(|a| !a.contains(':')).copied());
    p.opt("ipv6", addresses.iter().find(|a| a.contains(':')).copied());
    if let Some(reserved) = uri.get(&["reserved"]) {
        let bytes: Option<Vec<Value>> =
            reserved.split(',').map(|b| b.trim().parse::<u8>().ok().map(Value::from)).collect();
        p.set("reserved", bytes.map(Value::from).unwrap_or_else(|| reserved.into()));
    }
    p.opt("mtu", uri.get(&["mtu"]).and_then(|m| m.parse::<u32>().ok()));
    p.set("udp", true);
    Ok(p.0)
}

/// `anytls://password@host:port?sni=..&insecure=1#name`
fn anytls(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("anytls")?;
    p.set("password", uri.user("password")?);
    p.opt("sni", uri.get(&["sni", "peer"]));
    p.list("alpn", uri.get(&["alpn"]));
    p.opt("client-fingerprint", uri.get(&["fp", "fingerprint"]));
    p.flag("skip-cert-verify", uri.flag(&["insecure", "allowInsecure"]));
    p.set("udp", true);
    Ok(p.0)
}

/// 用户名和密码，有的链接把 `user:pass` 整体 base64
fn credentials(uri: &Uri) -> Option<(String, Option<String>)> {
    let user = uri.user.as_deref()?;
    let plain = if user.contains(':') {
        user.to_owned()
    } else {
        base64(user).filter(|d| d.contains(':')).unwrap_or(user.to_owned())
    };
    Some(match plain.split_once(':') {
        Some((name, password)) => (name.to_owned(), Some(password.to_owned())),
        None => (plain, None),
    })
}

fn socks(uri: &Uri) -> Result<Mapping> {
    let mut p = uri.proxy("socks5")?;
    if let Some((name, password)) = credentials(uri) {
        p.set("username", name);
        p.opt("password", password);
    }
    p.set("udp", true);
    Ok(p.0)
}

fn http(uri: &Uri, tls: bool) -> Result<Mapping> {
    let mut p = uri.proxy("http")?;
    if let Some((name, password)) = credentials(uri) {
        p.set("username", name);
        p.opt("password", password);
    }
    if tls {
        p.set("tls", true);
        p.opt("sni", uri.get(&["sni", "peer"]));
        p.flag("skip-cert-verify", uri.flag(&["insecure", "allowInsecure", "skip-cert-verify"]));
    }
    Ok(p.0)
}

#[cfg(test)]
mod tests;
