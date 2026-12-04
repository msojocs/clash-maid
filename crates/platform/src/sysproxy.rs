//! 系统代理的读写（docs/07-platform.md §2.2–2.3）。何时写、守护和恢复原设置由 cg-core 负责。
//!
//! 所有方法都是阻塞调用（WinINet 或外部命令），在异步代码中要放进 `spawn_blocking`。

use std::collections::BTreeSet;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyBackend {
    WinInet,
    Gnome,
    Kde,
    MacOs,
    Unsupported,
}

/// 系统代理设置。字段是 WinINet、GSettings 与 kioslaverc 的公共部分，读出后可以原样写回。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsProxyState {
    /// 手动代理是否开启
    pub manual: bool,
    /// 手动代理服务器，WinINet 的格式：`host:port`，或者按协议分开的 `http=host:port;https=host:port;socks=host:port`。
    /// 关闭时也保留，恢复时原样写回。
    pub server: String,
    pub bypass: Vec<String>,
    /// 自动配置脚本是否开启
    pub pac: bool,
    pub pac_url: String,
    /// 自动检测（WPAD）
    pub auto_detect: bool,
}

impl OsProxyState {
    /// 只开启手动代理
    pub fn manual(server: String, bypass: Vec<String>) -> Self {
        Self { manual: true, server, bypass, ..Self::default() }
    }

    /// 只开启自动配置脚本
    pub fn pac(url: String) -> Self {
        Self { pac: true, pac_url: url, ..Self::default() }
    }

    /// 是否开启了任意一种代理
    pub fn is_active(&self) -> bool {
        self.manual || self.pac || self.auto_detect
    }

    /// 手动代理开启，并且有一项指向 `host:port`
    pub fn proxies_to(&self, host: &str, port: u16) -> bool {
        self.manual
            && server_entries(&self.server)
                .filter_map(|(_, addr)| split_addr(addr))
                .any(|(h, p)| p == port && h.eq_ignore_ascii_case(host.trim_matches(['[', ']'])))
    }

    /// 开启的部分全都指向本机。多半是另一个已经不在运行的代理客户端留下的，恢复这样的设置只会导致断网。
    pub fn is_loopback(&self) -> bool {
        let mut hosts = Vec::new();
        if self.manual {
            hosts.extend(server_entries(&self.server).map(|(_, addr)| split_addr(addr).map(|(h, _)| h)));
        }
        if self.pac {
            hosts.push(url_host(&self.pac_url));
        }
        !hosts.is_empty() && hosts.into_iter().all(|h| h.is_some_and(is_loopback_host))
    }

    /// 生效的部分相同：开启的模式一致，手动代理的地址和绕过列表一致（忽略写法和顺序），PAC URL 一致。
    /// 守护用它判断系统设置有没有被改掉。
    pub fn equivalent(&self, other: &OsProxyState) -> bool {
        if (self.manual, self.pac, self.auto_detect) != (other.manual, other.pac, other.auto_detect) {
            return false;
        }
        let manual = !self.manual
            || (normalized_servers(&self.server) == normalized_servers(&other.server)
                && item_set(&self.bypass) == item_set(&other.bypass));
        let pac = !self.pac || self.pac_url.trim() == other.pac_url.trim();
        manual && pac
    }

    /// 仍然指向 `ours`（本应用写入的设置）：手动代理有一项地址相同，或者 PAC URL 除查询参数外相同
    pub fn still_points_to(&self, ours: &OsProxyState) -> bool {
        let manual = ours.manual
            && server_entries(&ours.server)
                .filter_map(|(_, addr)| split_addr(addr))
                .any(|(h, p)| self.proxies_to(h, p));
        let pac = ours.pac && self.pac && without_query(&self.pac_url) == without_query(&ours.pac_url);
        manual || pac
    }
}

pub trait SystemProxy: Send + Sync {
    fn backend(&self) -> ProxyBackend;

    /// 当前桌面环境会不会读取这里的设置。为 false 时照常写入，但界面上要提示（§2.2）。
    fn honored(&self) -> bool {
        true
    }

    fn read(&self) -> io::Result<OsProxyState>;

    fn write(&self, state: &OsProxyState) -> io::Result<()>;
}

/// 探测当前系统可用的实现。Linux/macOS 上要执行外部命令，结果应当保存下来复用。
pub fn detect() -> Arc<dyn SystemProxy> {
    #[cfg(windows)]
    {
        Arc::new(windows::WinInet)
    }
    #[cfg(target_os = "linux")]
    {
        linux::detect()
    }
    #[cfg(target_os = "macos")]
    {
        macos::detect()
    }
}

/// `host:port`，IPv6 地址加方括号
pub fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// 指向本应用的手动代理服务器。`socks` 表示端口同时接受 SOCKS5（mixed 端口）。
pub fn manual_server(host: &str, port: u16, socks: bool) -> String {
    let addr = host_port(host, port);
    if cfg!(windows) {
        // WinINet 的 socks= 只支持 SOCKS4，所有协议都走 HTTP 代理
        addr
    } else if socks {
        format!("http={addr};https={addr};socks={addr}")
    } else {
        format!("http={addr};https={addr}")
    }
}

/// 本机和私有网段。WinINet 不支持 CIDR，`172.16` 到 `172.31` 逐个列出。
pub fn default_bypass() -> Vec<String> {
    if cfg!(windows) {
        let mut list: Vec<String> = ["localhost", "127.*", "192.168.*", "10.*"].map(String::from).into();
        list.extend((16..=31).map(|i| format!("172.{i}.*")));
        list.extend(["*.local", "<local>"].map(String::from));
        list
    } else if cfg!(target_os = "macos") {
        ["localhost", "127.0.0.1", "192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12", "::1", "*.local"]
            .map(String::from)
            .into()
    } else {
        ["localhost", "127.0.0.1", "192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12", "::1"].map(String::from).into()
    }
}

/// 自定义列表为空时用默认值；`use_default` 开启时用“默认值 + 自定义”；否则只用自定义
pub fn bypass_list(custom: &[String], use_default: bool) -> Vec<String> {
    if !custom.is_empty() && !use_default {
        return custom.to_vec();
    }
    let mut list = default_bypass();
    for item in custom {
        if !list.contains(item) {
            list.push(item.clone());
        }
    }
    list
}

/// 设置页的输入：逗号、分号和换行都可以作分隔符
pub fn split_bypass(text: &str) -> Vec<String> {
    text.split([',', ';', '\n', '\r']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// `server` 中的各项：`(协议, 地址)`，不分协议的写法协议为 None
fn server_entries(server: &str) -> impl Iterator<Item = (Option<&str>, &str)> {
    server.split(';').map(str::trim).filter(|s| !s.is_empty()).map(|entry| match entry.split_once('=') {
        Some((protocol, addr)) => (Some(protocol.trim()), addr.trim()),
        None => (None, entry),
    })
}

/// 去掉可能带有的 `scheme://` 和结尾的 `/`，再拆出主机和端口。主机不带方括号。
fn split_addr(addr: &str) -> Option<(&str, u16)> {
    let addr = addr.split_once("://").map_or(addr, |(_, rest)| rest).trim_end_matches('/');
    let (host, port) = if let Some(rest) = addr.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        (host, rest.strip_prefix(':')?)
    } else {
        let (host, port) = addr.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host, port)
    };
    let port = port.parse().ok().filter(|&p| p != 0)?;
    (!host.is_empty()).then_some((host, port))
}

/// URL 中的主机，不带方括号
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if let Some(rest) = host_port.strip_prefix('[') {
        return rest.split_once(']').map(|(h, _)| h);
    }
    Some(host_port.split(':').next()?).filter(|h| !h.is_empty())
}

/// `协议=主机:端口` 的集合，协议和主机转为小写；不分协议的写法协议记为 `*`
fn normalized_servers(server: &str) -> BTreeSet<String> {
    server_entries(server)
        .map(|(protocol, addr)| {
            let protocol = protocol.unwrap_or("*").to_ascii_lowercase();
            match split_addr(addr) {
                Some((host, port)) => format!("{protocol}={}", host_port(&host.to_ascii_lowercase(), port)),
                None => format!("{protocol}={}", addr.to_ascii_lowercase()),
            }
        })
        .collect()
}

fn item_set(items: &[String]) -> BTreeSet<String> {
    items.iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect()
}

fn without_query(url: &str) -> &str {
    url.trim().split(['?', '#']).next().unwrap_or_default()
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 系统中只能表达一种模式时的取舍，顺序与 WinINet 的生效顺序一致
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    None,
    Manual,
    Pac,
    AutoDetect,
}

#[cfg(any(target_os = "linux", test))]
fn mode(state: &OsProxyState) -> Mode {
    if state.auto_detect {
        Mode::AutoDetect
    } else if state.pac && !state.pac_url.is_empty() {
        Mode::Pac
    } else if state.manual {
        Mode::Manual
    } else {
        Mode::None
    }
}

#[cfg(unix)]
struct Unsupported;

#[cfg(unix)]
impl SystemProxy for Unsupported {
    fn backend(&self) -> ProxyBackend {
        ProxyBackend::Unsupported
    }

    fn honored(&self) -> bool {
        false
    }

    fn read(&self) -> io::Result<OsProxyState> {
        Err(unsupported())
    }

    fn write(&self, _state: &OsProxyState) -> io::Result<()> {
        Err(unsupported())
    }
}

#[cfg(unix)]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "no supported system proxy backend")
}

/// 各协议的代理服务器。不分协议的写法用于 http 和 https。
#[cfg(unix)]
fn split_servers(server: &str, protocols: &[&'static str]) -> std::collections::HashMap<&'static str, (String, u16)> {
    let mut map = std::collections::HashMap::new();
    for (protocol, addr) in server_entries(server) {
        let Some((host, port)) = split_addr(addr) else { continue };
        let targets: &[&'static str] = match protocol {
            None => &["http", "https"],
            Some(p) => match protocols.iter().find(|known| known.eq_ignore_ascii_case(p)) {
                Some(known) => std::slice::from_ref(known),
                None => continue,
            },
        };
        for target in targets {
            map.insert(*target, (host.to_string(), port));
        }
    }
    map
}

/// 按固定的协议顺序拼成 `http=…;https=…`
#[cfg(any(unix, test))]
fn join_servers(servers: &std::collections::HashMap<&str, (String, u16)>, protocols: &[&str]) -> String {
    protocols
        .iter()
        .filter_map(|p| servers.get(p).map(|(host, port)| format!("{p}={}", host_port(host, *port))))
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::env;
    use std::fmt::Write as _;

    use super::*;
    use crate::cmd;

    const SCHEMA: &str = "org.gnome.system.proxy";
    /// GSettings 子 schema 与 kioslaverc 键共有的协议
    const PROTOCOLS: [&str; 4] = ["http", "https", "ftp", "socks"];
    const KDE_GROUP: &str = "Proxy Settings";
    const KDE_KEYS: [&str; 7] =
        ["ProxyType", "httpProxy", "httpsProxy", "ftpProxy", "socksProxy", "NoProxyFor", "Proxy Config Script"];

    pub(super) fn detect() -> Arc<dyn SystemProxy> {
        let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let gnome =
            cmd::run("gsettings", &["list-keys", SCHEMA]).is_ok().then(|| Gnome { honored: is_gnome_family(&desktop) });
        if is_kde(&desktop, env::var_os("KDE_SESSION_VERSION").is_some()) {
            let tools = [("kwriteconfig6", "kreadconfig6"), ("kwriteconfig5", "kreadconfig5")];
            if let Some((write, read)) =
                tools.into_iter().find(|(w, r)| cmd::find(w).is_some() && cmd::find(r).is_some())
            {
                tracing::info!("system proxy backend: KDE ({write})");
                return Arc::new(Kde { write, read, gnome });
            }
            tracing::warn!("KDE session without kwriteconfig, falling back to gsettings");
        }
        match gnome {
            Some(gnome) => {
                tracing::info!("system proxy backend: gsettings (desktop {desktop:?}, honored: {})", gnome.honored);
                Arc::new(gnome)
            }
            None => {
                tracing::warn!("no system proxy backend for desktop {desktop:?}");
                Arc::new(Unsupported)
            }
        }
    }

    fn desktops(value: &str) -> impl Iterator<Item = &str> {
        value.split(':').map(str::trim).filter(|s| !s.is_empty())
    }

    pub(super) fn is_kde(xdg_current_desktop: &str, kde_session: bool) -> bool {
        kde_session || desktops(xdg_current_desktop).any(|d| d.eq_ignore_ascii_case("KDE"))
    }

    /// Chromium 在这些桌面上读 GSettings，其他桌面（Xfce、Sway、Hyprland 等）只读环境变量
    pub(super) fn is_gnome_family(xdg_current_desktop: &str) -> bool {
        const FAMILY: [&str; 8] = ["GNOME", "Unity", "Cinnamon", "X-Cinnamon", "Budgie", "Pantheon", "Deepin", "UKUI"];
        desktops(xdg_current_desktop).any(|d| {
            FAMILY.iter().any(|f| d.eq_ignore_ascii_case(f))
                || d.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("GNOME-"))
        })
    }

    /// 各协议的代理服务器。不分协议的写法用于 http 和 https。
    pub(super) fn servers(server: &str) -> HashMap<&'static str, (String, u16)> {
        split_servers(server, &PROTOCOLS)
    }

    /// 按固定的协议顺序拼成 `http=…;https=…`
    fn join_servers(servers: &HashMap<&str, (String, u16)>) -> String {
        super::join_servers(servers, &PROTOCOLS)
    }

    // ---- GSettings ----

    #[derive(Clone, Copy)]
    struct Gnome {
        honored: bool,
    }

    impl SystemProxy for Gnome {
        fn backend(&self) -> ProxyBackend {
            ProxyBackend::Gnome
        }

        fn honored(&self) -> bool {
            self.honored
        }

        fn read(&self) -> io::Result<OsProxyState> {
            let text = cmd::run("gsettings", &["list-recursively", SCHEMA])?;
            Ok(from_gsettings(&parse_gsettings(&text)))
        }

        fn write(&self, state: &OsProxyState) -> io::Result<()> {
            for (schema, key, value) in gsettings_writes(state) {
                cmd::run("gsettings", &["set", &schema, key, &value])?;
            }
            Ok(())
        }
    }

    /// GVariant 文本格式中用到的几种值
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum GValue {
        Str(String),
        Strs(Vec<String>),
        Int(i64),
        Bool(bool),
        Other,
    }

    /// `gsettings list-recursively` 的输出，键名是相对 [`SCHEMA`] 的 `mode`、`http.host` 这种形式
    pub(super) fn parse_gsettings(text: &str) -> HashMap<String, GValue> {
        text.lines()
            .filter_map(|line| {
                let (schema, rest) = line.split_once(' ')?;
                let (key, value) = rest.split_once(' ')?;
                let name = match schema.strip_prefix(SCHEMA)? {
                    "" => key.to_string(),
                    sub => format!("{}.{key}", sub.strip_prefix('.')?),
                };
                Some((name, parse_value(value)))
            })
            .collect()
    }

    pub(super) fn parse_value(text: &str) -> GValue {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix("@as") {
            return parse_strs(rest.trim_start()).map_or(GValue::Other, GValue::Strs);
        }
        if text.starts_with('[') {
            return parse_strs(text).map_or(GValue::Other, GValue::Strs);
        }
        if text.starts_with(['\'', '"']) {
            return match parse_str(text) {
                Some((s, rest)) if rest.trim().is_empty() => GValue::Str(s),
                _ => GValue::Other,
            };
        }
        match text {
            "true" => GValue::Bool(true),
            "false" => GValue::Bool(false),
            // 整数可能带类型前缀，例如 `uint32 8080`
            _ => text.rsplit(' ').next().and_then(|n| n.parse().ok()).map_or(GValue::Other, GValue::Int),
        }
    }

    /// 开头的一个字符串字面量：返回内容和剩余部分
    fn parse_str(text: &str) -> Option<(String, &str)> {
        let mut chars = text.char_indices();
        let (_, quote) = chars.next()?;
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            if c == quote {
                return Some((out, &text[i + 1..]));
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next()?.1 {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'v' => out.push('\u{b}'),
                e @ ('u' | 'U') => {
                    let len = if e == 'u' { 4 } else { 8 };
                    let hex: String = (0..len).map(|_| chars.next().map(|(_, c)| c)).collect::<Option<_>>()?;
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            }
        }
        None
    }

    fn parse_strs(text: &str) -> Option<Vec<String>> {
        let mut rest = text.strip_prefix('[')?.trim_start();
        let mut items = Vec::new();
        if let Some(after) = rest.strip_prefix(']') {
            return after.trim().is_empty().then_some(items);
        }
        loop {
            let (item, after) = parse_str(rest)?;
            items.push(item);
            let after = after.trim_start();
            match after.strip_prefix(',') {
                Some(after) => rest = after.trim_start(),
                None => return after.strip_prefix(']')?.trim().is_empty().then_some(items),
            }
        }
    }

    pub(super) fn quote(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for c in s.chars() {
            match c {
                '\\' | '\'' => {
                    out.push('\\');
                    out.push(c);
                }
                '\n' => out.push_str("\\n"),
                c if c.is_control() => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    }

    /// 空数组要带类型，否则 GVariant 推断不出元素类型
    fn quote_list(items: &[String]) -> String {
        if items.is_empty() {
            return "@as []".into();
        }
        format!("[{}]", items.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", "))
    }

    pub(super) fn from_gsettings(values: &HashMap<String, GValue>) -> OsProxyState {
        let string = |key: &str| match values.get(key) {
            Some(GValue::Str(s)) => s.clone(),
            _ => String::new(),
        };
        let mut servers = HashMap::new();
        for protocol in PROTOCOLS {
            let host = string(&format!("{protocol}.host"));
            let port = match values.get(&format!("{protocol}.port")) {
                Some(GValue::Int(port)) => u16::try_from(*port).unwrap_or(0),
                _ => 0,
            };
            if !host.is_empty() && port != 0 {
                servers.insert(protocol, (host, port));
            }
        }
        let mode = string("mode");
        let pac_url = string("autoconfig-url");
        OsProxyState {
            manual: mode == "manual",
            server: join_servers(&servers),
            bypass: match values.get("ignore-hosts") {
                Some(GValue::Strs(items)) => items.clone(),
                _ => Vec::new(),
            },
            pac: mode == "auto" && !pac_url.is_empty(),
            auto_detect: mode == "auto" && pac_url.is_empty(),
            pac_url,
        }
    }

    /// `gsettings set` 的参数：`(schema, key, GVariant 文本)`。`mode` 放在最后，切换时其他键已经就绪。
    pub(super) fn gsettings_writes(state: &OsProxyState) -> Vec<(String, &'static str, String)> {
        let servers = servers(&state.server);
        let mut writes = Vec::new();
        for protocol in PROTOCOLS {
            let (host, port) = servers.get(protocol).cloned().unwrap_or_default();
            let schema = format!("{SCHEMA}.{protocol}");
            writes.push((schema.clone(), "host", quote(&host)));
            writes.push((schema, "port", port.to_string()));
        }
        writes.push((SCHEMA.into(), "ignore-hosts", quote_list(&state.bypass)));
        let (mode, url) = match mode(state) {
            Mode::None => ("none", state.pac_url.as_str()),
            Mode::Manual => ("manual", state.pac_url.as_str()),
            Mode::Pac => ("auto", state.pac_url.as_str()),
            // 自动配置 URL 为空时才是 WPAD
            Mode::AutoDetect => ("auto", ""),
        };
        writes.push((SCHEMA.into(), "autoconfig-url", quote(url)));
        writes.push((SCHEMA.into(), "mode", quote(mode)));
        writes
    }

    // ---- KDE ----

    struct Kde {
        write: &'static str,
        read: &'static str,
        /// GTK 程序和 Firefox 读 GSettings，有的话同时写一份
        gnome: Option<Gnome>,
    }

    impl SystemProxy for Kde {
        fn backend(&self) -> ProxyBackend {
            ProxyBackend::Kde
        }

        fn read(&self) -> io::Result<OsProxyState> {
            let mut values = HashMap::new();
            for key in KDE_KEYS {
                let value = cmd::run(self.read, &["--file", "kioslaverc", "--group", KDE_GROUP, "--key", key])?;
                values.insert(key, value.trim_end_matches('\n').to_string());
            }
            Ok(from_kde(&values))
        }

        fn write(&self, state: &OsProxyState) -> io::Result<()> {
            for (key, value) in kde_writes(state) {
                cmd::run(self.write, &["--file", "kioslaverc", "--group", KDE_GROUP, "--key", key, &value])?;
            }
            // 让已经运行的 KDE 程序重新读取 kioslaverc
            let signal = [
                "--session",
                "--type=signal",
                "/KIO/Scheduler",
                "org.kde.KIO.Scheduler.reparseSlaveConfiguration",
                "string:",
            ];
            if let Err(e) = cmd::run("dbus-send", &signal) {
                tracing::debug!("cannot notify KIO: {e}");
            }
            if let Some(gnome) = &self.gnome
                && let Err(e) = gnome.write(state)
            {
                tracing::debug!("cannot mirror the proxy to gsettings: {e}");
            }
            Ok(())
        }
    }

    /// kioslaverc 中的代理地址：KDE 自己写的是 `http://host port`，也接受 `host:port`
    pub(super) fn parse_kde_proxy(value: &str) -> Option<(String, u16)> {
        let value = value.trim();
        let addr = value.split_once("://").map_or(value, |(_, rest)| rest).trim_end_matches('/');
        let (host, port) = match addr.rsplit_once(' ') {
            Some((host, port)) => (host.trim().trim_matches(['[', ']']), port.parse().ok().filter(|&p| p != 0)?),
            None => split_addr(addr)?,
        };
        (!host.is_empty()).then(|| (host.to_string(), port))
    }

    pub(super) fn from_kde(values: &HashMap<&str, String>) -> OsProxyState {
        let get = |key: &str| values.get(key).map(String::as_str).unwrap_or("");
        let mut servers = HashMap::new();
        for (protocol, key) in PROTOCOLS.into_iter().zip(["httpProxy", "httpsProxy", "ftpProxy", "socksProxy"]) {
            if let Some(server) = parse_kde_proxy(get(key)) {
                servers.insert(protocol, server);
            }
        }
        // 4 是“使用环境变量”，没有对应的字段，按关闭处理
        let proxy_type = get("ProxyType").trim().parse::<u8>().unwrap_or(0);
        OsProxyState {
            manual: proxy_type == 1,
            server: join_servers(&servers),
            bypass: get("NoProxyFor").split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
            pac: proxy_type == 2,
            pac_url: get("Proxy Config Script").to_string(),
            auto_detect: proxy_type == 3,
        }
    }

    /// `ProxyType` 放在最后。`ReversedException` 为 true 时绕过列表的含义会反过来，所以总是写 false。
    pub(super) fn kde_writes(state: &OsProxyState) -> Vec<(&'static str, String)> {
        let servers = servers(&state.server);
        let addr = |protocol: &str, scheme: &str| {
            servers.get(protocol).map(|(host, port)| {
                let host = if host.contains(':') { format!("[{host}]") } else { host.clone() };
                format!("{scheme}://{host} {port}")
            })
        };
        let proxy_type = match mode(state) {
            Mode::None => 0,
            Mode::Manual => 1,
            Mode::Pac => 2,
            Mode::AutoDetect => 3,
        };
        vec![
            ("httpProxy", addr("http", "http").unwrap_or_default()),
            ("httpsProxy", addr("https", "http").unwrap_or_default()),
            ("ftpProxy", addr("ftp", "http").unwrap_or_default()),
            ("socksProxy", addr("socks", "socks").unwrap_or_default()),
            ("NoProxyFor", state.bypass.join(",")),
            ("Proxy Config Script", state.pac_url.clone()),
            ("ReversedException", "false".into()),
            ("ProxyType", proxy_type.to_string()),
        ]
    }
}

#[cfg(any(target_os = "macos", test))]
mod macos {
    use std::collections::HashMap;

    use super::*;

    const PROTOCOLS: [&str; 3] = ["http", "https", "socks"];

    #[cfg(target_os = "macos")]
    pub(super) fn detect() -> Arc<dyn SystemProxy> {
        if crate::cmd::find("networksetup").is_some() {
            tracing::info!("system proxy backend: macOS (networksetup)");
            Arc::new(MacOs)
        } else {
            tracing::warn!("networksetup not found");
            Arc::new(Unsupported)
        }
    }

    #[cfg(target_os = "macos")]
    struct MacOs;

    #[cfg(target_os = "macos")]
    impl SystemProxy for MacOs {
        fn backend(&self) -> ProxyBackend {
            ProxyBackend::MacOs
        }

        fn read(&self) -> io::Result<OsProxyState> {
            let service = primary_service()?;
            let web = crate::cmd::run("networksetup", &["-getwebproxy", service.as_str()])?;
            let secure = crate::cmd::run("networksetup", &["-getsecurewebproxy", service.as_str()])?;
            let socks = crate::cmd::run("networksetup", &["-getsocksfirewallproxy", service.as_str()])?;
            let bypass = crate::cmd::run("networksetup", &["-getproxybypassdomains", service.as_str()])?;
            let pac = crate::cmd::run("networksetup", &["-getautoproxyurl", service.as_str()])?;
            let auto = crate::cmd::run("networksetup", &["-getproxyautodiscovery", service.as_str()])?;
            Ok(from_networksetup(&web, &secure, &socks, &bypass, &pac, &auto))
        }

        fn write(&self, state: &OsProxyState) -> io::Result<()> {
            let services = enabled_services()?;
            if services.is_empty() {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no enabled network service"));
            }
            let servers = split_servers(&state.server, &PROTOCOLS);
            let mut last_err = None;
            let mut applied = false;
            for service in &services {
                match apply_service(service, state, &servers) {
                    Ok(()) => applied = true,
                    Err(e) => {
                        tracing::warn!(service, "cannot update system proxy: {e}");
                        last_err = Some(e);
                    }
                }
            }
            if applied { Ok(()) } else { Err(last_err.unwrap_or_else(unsupported)) }
        }
    }

    #[cfg(target_os = "macos")]
    fn apply_service(
        service: &str,
        state: &OsProxyState,
        servers: &HashMap<&'static str, (String, u16)>,
    ) -> io::Result<()> {
        for (proto, set_cmd, state_cmd) in [
            ("http", "-setwebproxy", "-setwebproxystate"),
            ("https", "-setsecurewebproxy", "-setsecurewebproxystate"),
            ("socks", "-setsocksfirewallproxy", "-setsocksfirewallproxystate"),
        ] {
            if state.manual
                && let Some((host, port)) = servers.get(proto)
            {
                let port = port.to_string();
                crate::cmd::run("networksetup", &[set_cmd, service, host.as_str(), port.as_str()])?;
                crate::cmd::run("networksetup", &[state_cmd, service, "on"])?;
            } else {
                crate::cmd::run("networksetup", &[state_cmd, service, "off"])?;
            }
        }
        let mut bypass_args: Vec<&str> = vec!["-setproxybypassdomains", service];
        if state.bypass.is_empty() {
            bypass_args.push("Empty");
        } else {
            bypass_args.extend(state.bypass.iter().map(String::as_str));
        }
        crate::cmd::run("networksetup", &bypass_args)?;

        if state.pac && !state.pac_url.is_empty() {
            crate::cmd::run("networksetup", &["-setautoproxyurl", service, state.pac_url.as_str()])?;
            crate::cmd::run("networksetup", &["-setautoproxystate", service, "on"])?;
        } else {
            crate::cmd::run("networksetup", &["-setautoproxystate", service, "off"])?;
        }
        let auto = if state.auto_detect { "on" } else { "off" };
        crate::cmd::run("networksetup", &["-setproxyautodiscovery", service, auto])?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn enabled_services() -> io::Result<Vec<String>> {
        let text = crate::cmd::run("networksetup", &["-listallnetworkservices"])?;
        Ok(parse_services(&text))
    }

    /// 优先用默认路由对应的网络服务，找不到时退回第一个启用的服务
    #[cfg(target_os = "macos")]
    fn primary_service() -> io::Result<String> {
        let services = enabled_services()?;
        if let Ok(route) = crate::cmd::run("route", &["-n", "get", "default"])
            && let Some(iface) = parse_default_interface(&route)
            && let Ok(order) = crate::cmd::run("networksetup", &["-listnetworkserviceorder"])
            && let Some(service) = service_for_device(&order, &iface)
            && services.iter().any(|s| s == &service)
        {
            return Ok(service);
        }
        services.into_iter().next().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no enabled network service"))
    }

    pub(super) fn parse_services(text: &str) -> Vec<String> {
        text.lines()
            .skip(1)
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('*'))
            .map(String::from)
            .collect()
    }

    pub(super) fn parse_default_interface(text: &str) -> Option<String> {
        text.lines()
            .find_map(|line| line.trim().strip_prefix("interface:"))
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    /// `networksetup -listnetworkserviceorder` 的输出里每两行一组：
    /// `(1) Wi-Fi` / `(Hardware Port: Wi-Fi, Device: en0)`
    pub(super) fn service_for_device(order: &str, device: &str) -> Option<String> {
        let mut current: Option<&str> = None;
        let needle = format!("Device: {device})");
        for line in order.lines().map(str::trim) {
            if line.starts_with('(')
                && let Some((prefix, name)) = line.split_once(") ")
                && prefix[1..].bytes().all(|b| b.is_ascii_digit())
            {
                current = Some(name.trim());
            } else if line.contains(&needle)
                && let Some(service) = current
            {
                return Some(service.to_owned());
            }
        }
        None
    }

    fn parse_kv<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        text.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim())
    }

    fn parse_manual_proxy(text: &str) -> (bool, Option<(String, u16)>) {
        let enabled = parse_kv(text, "Enabled").is_some_and(|v| v.eq_ignore_ascii_case("yes"));
        let server = parse_kv(text, "Server").unwrap_or("");
        let port = parse_kv(text, "Port").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
        let addr = (!server.is_empty() && port != 0).then(|| (server.to_owned(), port));
        (enabled, addr)
    }

    pub(super) fn from_networksetup(
        web: &str,
        secure: &str,
        socks: &str,
        bypass: &str,
        pac: &str,
        auto: &str,
    ) -> OsProxyState {
        let mut servers = HashMap::new();
        let mut manual = false;
        for (proto, text) in [("http", web), ("https", secure), ("socks", socks)] {
            let (enabled, addr) = parse_manual_proxy(text);
            if enabled && let Some(addr) = addr {
                manual = true;
                servers.insert(proto, addr);
            }
        }
        let bypass: Vec<String> = bypass
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("There aren't any bypass domains"))
            .map(String::from)
            .collect();
        let pac_enabled = parse_kv(pac, "Enabled").is_some_and(|v| v.eq_ignore_ascii_case("yes"));
        let pac_url = parse_kv(pac, "URL").filter(|&u| !u.is_empty() && u != "(null)").unwrap_or("").to_owned();
        let auto_detect = parse_kv(auto, "Auto Proxy Discovery").is_some_and(|v| v.eq_ignore_ascii_case("on"));
        OsProxyState {
            manual,
            server: join_servers(&servers, &PROTOCOLS),
            bypass,
            pac: pac_enabled,
            pac_url,
            auto_detect,
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::ptr;

    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::NetworkManagement::Rras::{ERROR_BUFFER_TOO_SMALL, RASENTRYNAMEW, RasEnumEntriesW};
    use windows_sys::Win32::Networking::WinInet::{
        INTERNET_OPTION_PER_CONNECTION_OPTION, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
        INTERNET_PER_CONN_AUTOCONFIG_URL, INTERNET_PER_CONN_FLAGS, INTERNET_PER_CONN_FLAGS_UI,
        INTERNET_PER_CONN_OPTION_LISTW, INTERNET_PER_CONN_OPTIONW, INTERNET_PER_CONN_OPTIONW_0,
        INTERNET_PER_CONN_PROXY_BYPASS, INTERNET_PER_CONN_PROXY_SERVER, InternetQueryOptionW, InternetSetOptionW,
        PROXY_TYPE_AUTO_DETECT, PROXY_TYPE_AUTO_PROXY_URL, PROXY_TYPE_DIRECT, PROXY_TYPE_PROXY,
    };
    use windows_sys::core::PWSTR;

    use super::*;
    use crate::reg::wide;

    pub(super) struct WinInet;

    impl SystemProxy for WinInet {
        fn backend(&self) -> ProxyBackend {
            ProxyBackend::WinInet
        }

        /// 读局域网连接的设置
        fn read(&self) -> io::Result<OsProxyState> {
            let mut options = [
                number_option(INTERNET_PER_CONN_FLAGS_UI, 0),
                number_option(INTERNET_PER_CONN_PROXY_SERVER, 0),
                number_option(INTERNET_PER_CONN_PROXY_BYPASS, 0),
                number_option(INTERNET_PER_CONN_AUTOCONFIG_URL, 0),
            ];
            // 旧系统不认识 FLAGS_UI
            if query(&mut options).is_err() {
                options[0].dwOption = INTERNET_PER_CONN_FLAGS;
                query(&mut options)?;
            }
            // SAFETY: 查询成功后第一项是数值，其余是 GlobalAlloc 分配的字符串（可能为空指针），各取一次
            let (flags, server, bypass, pac_url) = unsafe {
                (
                    options[0].Value.dwValue,
                    take_string(options[1].Value.pszValue),
                    take_string(options[2].Value.pszValue),
                    take_string(options[3].Value.pszValue),
                )
            };
            Ok(OsProxyState {
                manual: flags & PROXY_TYPE_PROXY != 0,
                server,
                bypass: bypass.split(';').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
                pac: flags & PROXY_TYPE_AUTO_PROXY_URL != 0,
                pac_url,
                auto_detect: flags & PROXY_TYPE_AUTO_DETECT != 0,
            })
        }

        /// 写局域网连接和所有拨号、VPN 连接，然后通知其他程序
        fn write(&self, state: &OsProxyState) -> io::Result<()> {
            set(None, state)?;
            match ras_entries() {
                Ok(entries) => {
                    for entry in entries {
                        if let Err(e) = set(Some(&entry), state) {
                            tracing::warn!("cannot set the proxy of connection {entry:?}: {e}");
                        }
                    }
                }
                Err(e) => tracing::warn!("cannot enumerate dial-up connections: {e}"),
            }
            for option in [INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
                // SAFETY: 这两个选项不带数据
                if unsafe { InternetSetOptionW(ptr::null(), option, ptr::null(), 0) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }
    }

    fn number_option(option: u32, value: u32) -> INTERNET_PER_CONN_OPTIONW {
        INTERNET_PER_CONN_OPTIONW { dwOption: option, Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: value } }
    }

    fn string_option(option: u32, value: &mut [u16]) -> INTERNET_PER_CONN_OPTIONW {
        INTERNET_PER_CONN_OPTIONW {
            dwOption: option,
            Value: INTERNET_PER_CONN_OPTIONW_0 { pszValue: value.as_mut_ptr() },
        }
    }

    fn option_list(connection: PWSTR, options: &mut [INTERNET_PER_CONN_OPTIONW]) -> INTERNET_PER_CONN_OPTION_LISTW {
        INTERNET_PER_CONN_OPTION_LISTW {
            dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            pszConnection: connection,
            dwOptionCount: options.len() as u32,
            dwOptionError: 0,
            pOptions: options.as_mut_ptr(),
        }
    }

    fn query(options: &mut [INTERNET_PER_CONN_OPTIONW]) -> io::Result<()> {
        let mut list = option_list(ptr::null_mut(), options);
        let mut size = list.dwSize;
        // SAFETY: list 和 options 在调用期间有效
        let ok = unsafe {
            InternetQueryOptionW(ptr::null(), INTERNET_OPTION_PER_CONNECTION_OPTION, (&raw mut list).cast(), &mut size)
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// 读出字符串并释放
    ///
    /// # Safety
    /// `p` 为空，或者是 InternetQueryOptionW 返回的、以 0 结尾的字符串
    unsafe fn take_string(p: PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: 由调用方保证以 0 结尾
        let s = unsafe {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        };
        // SAFETY: 字符串由 GlobalAlloc 分配，只释放一次
        unsafe { GlobalFree(p.cast()) };
        s
    }

    /// `connection` 为 None 表示局域网连接
    fn set(connection: Option<&str>, state: &OsProxyState) -> io::Result<()> {
        let mut flags = PROXY_TYPE_DIRECT;
        if state.manual {
            flags |= PROXY_TYPE_PROXY;
        }
        if state.pac {
            flags |= PROXY_TYPE_AUTO_PROXY_URL;
        }
        if state.auto_detect {
            flags |= PROXY_TYPE_AUTO_DETECT;
        }
        let mut connection = connection.map(wide);
        let mut server = wide(&state.server);
        let mut bypass = wide(&state.bypass.join(";"));
        let mut pac_url = wide(&state.pac_url);
        let mut options = [
            number_option(INTERNET_PER_CONN_FLAGS_UI, flags),
            string_option(INTERNET_PER_CONN_PROXY_SERVER, &mut server),
            string_option(INTERNET_PER_CONN_PROXY_BYPASS, &mut bypass),
            string_option(INTERNET_PER_CONN_AUTOCONFIG_URL, &mut pac_url),
        ];
        let connection = connection.as_mut().map_or(ptr::null_mut(), |c| c.as_mut_ptr());
        let apply = |options: &mut [INTERNET_PER_CONN_OPTIONW]| {
            let list = option_list(connection, options);
            // SAFETY: list、options 和其中的字符串在调用期间有效
            let ok = unsafe {
                InternetSetOptionW(
                    ptr::null(),
                    INTERNET_OPTION_PER_CONNECTION_OPTION,
                    (&raw const list).cast(),
                    list.dwSize,
                )
            };
            if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        };
        if apply(&mut options).is_err() {
            options[0].dwOption = INTERNET_PER_CONN_FLAGS;
            apply(&mut options)?;
        }
        Ok(())
    }

    /// 所有拨号和 VPN 连接的名称
    fn ras_entries() -> io::Result<Vec<String>> {
        let entry_size = size_of::<RASENTRYNAMEW>();
        let blank = RASENTRYNAMEW { dwSize: entry_size as u32, ..Default::default() };
        let mut entries = vec![blank];
        let mut bytes = entry_size as u32;
        let mut count = 0;
        // SAFETY: entries 有 bytes 字节，每一项的 dwSize 都已设置
        let mut code =
            unsafe { RasEnumEntriesW(ptr::null(), ptr::null(), entries.as_mut_ptr(), &mut bytes, &mut count) };
        if code == ERROR_BUFFER_TOO_SMALL {
            entries = vec![blank; (bytes as usize).div_ceil(entry_size)];
            bytes = (entries.len() * entry_size) as u32;
            // SAFETY: 同上
            code = unsafe { RasEnumEntriesW(ptr::null(), ptr::null(), entries.as_mut_ptr(), &mut bytes, &mut count) };
        }
        if code != 0 {
            return Err(io::Error::other(format!("RasEnumEntriesW failed with {code}")));
        }
        Ok(entries
            .iter()
            .take(count as usize)
            .map(|e| {
                let len = e.szEntryName.iter().position(|&c| c == 0).unwrap_or(e.szEntryName.len());
                String::from_utf16_lossy(&e.szEntryName[..len])
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn addresses() {
        assert_eq!(host_port("127.0.0.1", 7890), "127.0.0.1:7890");
        assert_eq!(host_port("::1", 7890), "[::1]:7890");
        assert_eq!(split_addr("[::1]:7890"), Some(("::1", 7890)));
        assert_eq!(split_addr("http://proxy.corp:8080/"), Some(("proxy.corp", 8080)));
        assert_eq!(split_addr("::1:7890"), None);
        assert_eq!(split_addr("host:0"), None);
        assert_eq!(url_host("http://127.0.0.1:33331/pac?t=1"), Some("127.0.0.1"));
        assert_eq!(url_host("http://user@[::1]:80/x"), Some("::1"));
        assert_eq!(url_host("not a url"), None);
    }

    #[test]
    fn bypass_rules() {
        let defaults = default_bypass();
        assert_eq!(bypass_list(&[], false), defaults);
        let custom = strings(&["*.corp", "localhost"]);
        assert_eq!(bypass_list(&custom, false), custom);
        let combined = bypass_list(&custom, true);
        assert_eq!(combined.len(), defaults.len() + 1);
        assert_eq!(combined.last().map(String::as_str), Some("*.corp"));
        assert_eq!(split_bypass("a.com, b.com;\nc.com\r\n;;"), strings(&["a.com", "b.com", "c.com"]));
        if cfg!(windows) {
            assert!(defaults.contains(&"172.31.*".to_string()) && defaults.contains(&"<local>".to_string()));
        }
    }

    #[test]
    fn points_to_us() {
        let ours = OsProxyState::manual(manual_server("127.0.0.1", 7897, true), Vec::new());
        assert!(ours.proxies_to("127.0.0.1", 7897));
        assert!(!ours.proxies_to("127.0.0.1", 7890));
        assert!(ours.is_loopback());
        assert!(!OsProxyState { manual: false, ..ours.clone() }.proxies_to("127.0.0.1", 7897));

        let v6 = OsProxyState::manual(manual_server("::1", 7897, false), Vec::new());
        assert!(v6.proxies_to("::1", 7897) && v6.proxies_to("[::1]", 7897));

        let corp = OsProxyState::manual("http=proxy.corp:8080;https=127.0.0.1:1".into(), Vec::new());
        assert!(!corp.is_loopback());
        assert!(OsProxyState::pac("http://localhost:1234/pac".into()).is_loopback());
        assert!(!OsProxyState::pac("http://wpad.corp/proxy.pac".into()).is_loopback());
        assert!(!OsProxyState { auto_detect: true, ..Default::default() }.is_loopback());
        assert!(!OsProxyState::default().is_loopback());
    }

    #[test]
    fn comparisons() {
        let ours = OsProxyState::manual("http=127.0.0.1:7897;socks=127.0.0.1:7897".into(), strings(&["a", "b"]));
        let reordered = OsProxyState {
            server: "SOCKS=127.0.0.1:7897; http=http://127.0.0.1:7897/".into(),
            bypass: strings(&["B", "a", ""]),
            pac_url: "http://ignored/".into(),
            ..ours.clone()
        };
        assert!(ours.equivalent(&reordered));
        assert!(!ours.equivalent(&OsProxyState { auto_detect: true, ..ours.clone() }));
        assert!(!ours.equivalent(&OsProxyState { bypass: strings(&["a"]), ..ours.clone() }));
        assert!(!ours.equivalent(&OsProxyState { server: "http=127.0.0.1:7890".into(), ..ours.clone() }));
        let off = OsProxyState { manual: false, ..ours.clone() };
        assert!(off.equivalent(&OsProxyState::default()));

        // 别的程序在我们的设置上改了绕过列表：仍然指向我们
        assert!(OsProxyState { bypass: Vec::new(), ..ours.clone() }.still_points_to(&ours));
        assert!(!OsProxyState::manual("corp:8080".into(), Vec::new()).still_points_to(&ours));
        assert!(!off.still_points_to(&ours));

        let pac = OsProxyState::pac("http://127.0.0.1:33331/pac?t=00000000".into());
        assert!(OsProxyState::pac("http://127.0.0.1:33331/pac?t=ffffffff".into()).still_points_to(&pac));
        assert!(!OsProxyState::pac("http://127.0.0.1:1/pac".into()).still_points_to(&pac));
        assert!(!pac.equivalent(&OsProxyState::pac("http://127.0.0.1:33331/pac?t=ffffffff".into())));
    }

    #[test]
    fn single_mode_precedence() {
        let mut state = OsProxyState::manual("a:1".into(), Vec::new());
        assert_eq!(mode(&state), Mode::Manual);
        state.pac = true;
        assert_eq!(mode(&state), Mode::Manual, "PAC without a URL is ignored");
        state.pac_url = "http://x/pac".into();
        assert_eq!(mode(&state), Mode::Pac);
        state.auto_detect = true;
        assert_eq!(mode(&state), Mode::AutoDetect);
        assert_eq!(mode(&OsProxyState::default()), Mode::None);
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use std::collections::HashMap;

        use super::super::linux::*;
        use super::*;

        #[test]
        fn desktops() {
            assert!(is_kde("KDE", false));
            assert!(is_kde("ubuntu:GNOME", true));
            assert!(!is_kde("ubuntu:GNOME", false));
            assert!(is_gnome_family("ubuntu:GNOME"));
            assert!(is_gnome_family("X-Cinnamon"));
            assert!(is_gnome_family("GNOME-Flashback:GNOME"));
            assert!(!is_gnome_family("XFCE"));
            assert!(!is_gnome_family("sway"));
            assert!(!is_gnome_family(""));
        }

        #[test]
        fn gvariant_values() {
            assert_eq!(parse_value("'it\\'s'"), GValue::Str("it's".into()));
            assert_eq!(parse_value(r#""a'b\\cé""#), GValue::Str("a'b\\cé".into()));
            assert_eq!(parse_value("@as []"), GValue::Strs(Vec::new()));
            assert_eq!(parse_value("[]"), GValue::Strs(Vec::new()));
            assert_eq!(parse_value("['a', \"b,c\" ,'d']"), GValue::Strs(strings(&["a", "b,c", "d"])));
            assert_eq!(parse_value("8080"), GValue::Int(8080));
            assert_eq!(parse_value("uint32 8080"), GValue::Int(8080));
            assert_eq!(parse_value("true"), GValue::Bool(true));
            assert_eq!(parse_value("'unterminated"), GValue::Other);
            assert_eq!(parse_value("['a' 'b']"), GValue::Other);
            for s in ["plain", "it's", "back\\slash", "new\nline", "tab\there"] {
                assert_eq!(parse_value(&quote(s)), GValue::Str(s.into()), "{s:?}");
            }
        }

        const SAMPLE: &str = "\
org.gnome.system.proxy autoconfig-url 'http://10.0.0.1/proxy.pac'
org.gnome.system.proxy ignore-hosts ['localhost', '*.corp']
org.gnome.system.proxy mode 'manual'
org.gnome.system.proxy use-same-proxy false
org.gnome.system.proxy.ftp host ''
org.gnome.system.proxy.ftp port 0
org.gnome.system.proxy.http enabled false
org.gnome.system.proxy.http host 'proxy.corp'
org.gnome.system.proxy.http port 3128
org.gnome.system.proxy.https host 'proxy.corp'
org.gnome.system.proxy.https port 3128
org.gnome.system.proxy.socks host '::1'
org.gnome.system.proxy.socks port 1080
org.gnome.system.proxyx mode 'bogus'
";

        #[test]
        fn gsettings_round_trip() {
            let values = parse_gsettings(SAMPLE);
            assert_eq!(values.get("mode"), Some(&GValue::Str("manual".into())));
            assert_eq!(values.get("http.port"), Some(&GValue::Int(3128)));
            let state = from_gsettings(&values);
            assert_eq!(
                state,
                OsProxyState {
                    manual: true,
                    server: "http=proxy.corp:3128;https=proxy.corp:3128;socks=[::1]:1080".into(),
                    bypass: strings(&["localhost", "*.corp"]),
                    pac: false,
                    pac_url: "http://10.0.0.1/proxy.pac".into(),
                    auto_detect: false,
                }
            );

            let writes = gsettings_writes(&state);
            let (schema, key, value) = writes.last().unwrap();
            assert_eq!((schema.as_str(), *key, value.as_str()), ("org.gnome.system.proxy", "mode", "'manual'"));
            // 写入的值再按 list-recursively 的格式读回来，应当得到同样的设置
            let text: String = writes.iter().map(|(s, k, v)| format!("{s} {k} {v}\n")).collect();
            assert_eq!(from_gsettings(&parse_gsettings(&text)), state);
        }

        #[test]
        fn gsettings_modes() {
            let write_mode = |state: &OsProxyState| {
                let writes = gsettings_writes(state);
                let get = |key: &str| writes.iter().find(|(_, k, _)| *k == key).unwrap().2.clone();
                (get("mode"), get("autoconfig-url"), get("ignore-hosts"))
            };
            let pac = OsProxyState::pac("http://127.0.0.1:9/pac?t=1".into());
            assert_eq!(write_mode(&pac), ("'auto'".into(), "'http://127.0.0.1:9/pac?t=1'".into(), "@as []".into()));
            let wpad = OsProxyState { auto_detect: true, pac_url: "http://keep".into(), ..Default::default() };
            assert_eq!(write_mode(&wpad).1, "''");
            let off = OsProxyState { pac_url: "http://keep".into(), ..Default::default() };
            assert_eq!(write_mode(&off).0, "'none'");
            assert_eq!(write_mode(&off).1, "'http://keep'");

            // 不分协议的写法用于 http 和 https
            let plain = gsettings_writes(&OsProxyState::manual("127.0.0.1:7890".into(), Vec::new()));
            let hosts: Vec<_> =
                plain.iter().filter(|(_, k, _)| *k == "host").map(|(s, _, v)| (s.as_str(), v.as_str())).collect();
            assert_eq!(
                hosts,
                [
                    ("org.gnome.system.proxy.http", "'127.0.0.1'"),
                    ("org.gnome.system.proxy.https", "'127.0.0.1'"),
                    ("org.gnome.system.proxy.ftp", "''"),
                    ("org.gnome.system.proxy.socks", "''"),
                ]
            );
        }

        #[test]
        fn kde_round_trip() {
            assert_eq!(parse_kde_proxy("http://127.0.0.1 7890"), Some(("127.0.0.1".into(), 7890)));
            assert_eq!(parse_kde_proxy("http://proxy.corp:3128/"), Some(("proxy.corp".into(), 3128)));
            assert_eq!(parse_kde_proxy("socks://[::1] 1080"), Some(("::1".into(), 1080)));
            assert_eq!(parse_kde_proxy(""), None);
            assert_eq!(parse_kde_proxy("http://host 0"), None);

            let state = OsProxyState {
                manual: true,
                server: manual_server("127.0.0.1", 7897, true),
                bypass: strings(&["localhost", "10.0.0.0/8"]),
                pac: false,
                pac_url: "http://old/pac".into(),
                auto_detect: false,
            };
            let writes = kde_writes(&state);
            assert_eq!(writes.last().unwrap(), &("ProxyType", "1".to_string()));
            let values: HashMap<&str, String> = writes.iter().cloned().collect();
            assert_eq!(values["httpsProxy"], "http://127.0.0.1 7897");
            assert_eq!(values["socksProxy"], "socks://127.0.0.1 7897");
            assert_eq!(values["ftpProxy"], "");
            assert_eq!(values["NoProxyFor"], "localhost,10.0.0.0/8");
            assert_eq!(values["ReversedException"], "false");
            assert_eq!(from_kde(&values), state);

            let env_mode: HashMap<&str, String> = [("ProxyType", "4".to_string())].into();
            assert!(!from_kde(&env_mode).is_active());
        }
    }

    mod macos_tests {
        use super::super::macos::*;
        use super::*;

        #[test]
        fn parses_network_services_and_device_order() {
            let list = "An asterisk (*) denotes that a network service is disabled.\n\
                        Wi-Fi\n\
                        *Thunderbolt Bridge\n\
                        USB 10/100/1000 LAN\n";
            assert_eq!(parse_services(list), strings(&["Wi-Fi", "USB 10/100/1000 LAN"]));

            let route = "   route to: default\n  interface: en0\n";
            assert_eq!(parse_default_interface(route).as_deref(), Some("en0"));

            let order = "(1) USB 10/100/1000 LAN\n\
                         (Hardware Port: USB 10/100/1000 LAN, Device: en5)\n\n\
                         (2) Wi-Fi\n\
                         (Hardware Port: Wi-Fi, Device: en0)\n";
            assert_eq!(service_for_device(order, "en0").as_deref(), Some("Wi-Fi"));
            assert_eq!(service_for_device(order, "en9"), None);
        }

        #[test]
        fn parses_networksetup_state() {
            let web = "Enabled: Yes\nServer: 127.0.0.1\nPort: 7897\nAuthenticated Proxy Enabled: 0\n";
            let secure = "Enabled: Yes\nServer: 127.0.0.1\nPort: 7897\nAuthenticated Proxy Enabled: 0\n";
            let socks = "Enabled: Yes\nServer: ::1\nPort: 7897\nAuthenticated Proxy Enabled: 0\n";
            let bypass = "localhost\n127.0.0.1\n*.local\n";
            let pac = "URL: (null)\nEnabled: No\n";
            let auto = "Auto Proxy Discovery: Off\n";
            let state = from_networksetup(web, secure, socks, bypass, pac, auto);
            assert_eq!(
                state,
                OsProxyState {
                    manual: true,
                    server: "http=127.0.0.1:7897;https=127.0.0.1:7897;socks=[::1]:7897".into(),
                    bypass: strings(&["localhost", "127.0.0.1", "*.local"]),
                    pac: false,
                    pac_url: String::new(),
                    auto_detect: false,
                }
            );

            let off = from_networksetup(
                "Enabled: No\nServer: 127.0.0.1\nPort: 7897\n",
                "Enabled: No\nServer: \nPort: 0\n",
                "Enabled: No\nServer: \nPort: 0\n",
                "There aren't any bypass domains set on Wi-Fi.\n",
                "URL: http://127.0.0.1:33331/pac\nEnabled: Yes\n",
                "Auto Proxy Discovery: On\n",
            );
            assert_eq!(
                off,
                OsProxyState {
                    manual: false,
                    server: String::new(),
                    bypass: Vec::new(),
                    pac: true,
                    pac_url: "http://127.0.0.1:33331/pac".into(),
                    auto_detect: true,
                }
            );
        }
    }
}
