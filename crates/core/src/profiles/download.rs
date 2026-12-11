//! 订阅下载（docs/05-profiles.md §4.1）：按策略依次尝试，流式读取并限制大小。

use std::collections::HashMap;
use std::error::Error as _;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

use cm_config::profile::SubscriptionUsage;
use cm_config::subscription::{self, MAX_BODY_BYTES};
use parking_lot::Mutex;
use reqwest::header::{CONTENT_DISPOSITION, HeaderMap, HeaderValue, USER_AGENT};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::error::{CoreError, ErrorKind, Result};
use crate::runtime::RuntimeConfig;
use crate::runtime::service::listen_host;

const MAX_REDIRECTS: usize = 10;
/// 连不上（比如直连被丢包）时不等到整个请求超时，早点换下一种策略
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 公共 GitHub 镜像前缀：官方源失败时依次回退（仅对 `https://github.com/` 生效）
pub const GITHUB_MIRRORS: [&str; 3] = ["https://ghfast.top", "https://gh-proxy.com", "https://ghproxy.net"];

pub fn default_github_mirrors() -> Vec<String> {
    GITHUB_MIRRORS.iter().map(|s| (*s).to_owned()).collect()
}

/// 生成待尝试的 `(源索引, URL)` 列表：`0` 表示官方源，`1..` 对应 `mirrors` 中的镜像。
/// 优先尝试 `preferred` 对应的源，其余按顺序回退。
/// 仅当 `url` 指向 `https://github.com/`，或镜像本身是本地环回地址（测试用）时才拼接镜像前缀。
pub fn github_mirror_candidates(url: &str, mirrors: &[String], preferred: usize) -> Vec<(usize, String)> {
    let mut sources = Vec::with_capacity(1 + mirrors.len());
    sources.push((0, url.to_owned()));
    let is_github = url.starts_with("https://github.com/");
    for (idx, mirror) in mirrors.iter().enumerate() {
        let prefix = mirror.trim().trim_end_matches('/');
        if prefix.is_empty() {
            continue;
        }
        if is_github || is_loopback_prefix(prefix) {
            sources.push((idx + 1, format!("{prefix}/{url}")));
        }
    }
    if let Some(pos) = sources.iter().position(|(idx, _)| *idx == preferred)
        && pos > 0
    {
        let item = sources.remove(pos);
        sources.insert(0, item);
    }
    sources
}

fn is_loopback_prefix(prefix: &str) -> bool {
    prefix.starts_with("http://127.0.0.1")
        || prefix.starts_with("http://[::1]")
        || prefix.starts_with("http://localhost")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Strategy {
    Direct,
    /// 通过本应用内核的 mixed / http 端口
    CoreProxy,
    /// 环境变量或系统设置中的代理
    SystemProxy,
}

impl Strategy {
    /// 失败后依次尝试的顺序
    pub const FALLBACK: [Strategy; 3] = [Strategy::Direct, Strategy::CoreProxy, Strategy::SystemProxy];

    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::Direct => "profiles.strategy.direct",
            Self::CoreProxy => "profiles.strategy.core_proxy",
            Self::SystemProxy => "profiles.strategy.system_proxy",
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Direct => "direct",
            Self::CoreProxy => "core proxy",
            Self::SystemProxy => "system proxy",
        })
    }
}

/// 内核入站端口的地址
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CoreProxy {
    pub host: IpAddr,
    pub port: u16,
    /// `authentication` 中的第一组用户名和密码
    pub auth: Option<(String, String)>,
}

impl fmt::Debug for CoreProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreProxy").field("host", &self.host).field("port", &self.port).finish_non_exhaustive()
    }
}

impl CoreProxy {
    pub fn from_config(config: &RuntimeConfig) -> Option<Self> {
        let port = config.proxy_port()?;
        let host = match listen_host(&config.config) {
            host if host.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            host => host,
        };
        Some(Self { host, port, auth: first_credential(&config.config) })
    }

    pub(crate) fn url(&self) -> String {
        match self.host {
            IpAddr::V4(ip) => format!("http://{ip}:{}", self.port),
            IpAddr::V6(ip) => format!("http://[{ip}]:{}", self.port),
        }
    }
}

fn first_credential(config: &Mapping) -> Option<(String, String)> {
    let first = config.get("authentication")?.as_sequence()?.iter().find_map(Value::as_str)?;
    let (user, pass) = first.split_once(':')?;
    Some((user.to_owned(), pass.to_owned()))
}

pub struct Request<'a> {
    pub url: &'a str,
    /// 为空时使用默认 UA
    pub user_agent: Option<&'a str>,
    pub timeout: Duration,
    pub accept_invalid_certs: bool,
    /// 订阅选项中的策略，或者“通过内核代理更新”
    pub preferred: Strategy,
    /// 内核没有运行时为 None，跳过内核代理
    pub core_proxy: Option<CoreProxy>,
}

#[derive(Clone, Debug)]
pub struct Downloaded {
    /// 去掉了 BOM 的正文
    pub text: String,
    pub usage: Option<SubscriptionUsage>,
    /// content-disposition 中的文件名（不含扩展名）
    pub file_name: Option<String>,
    /// 分钟
    pub update_interval: Option<u64>,
    pub home: Option<String>,
    pub strategy: Strategy,
}

/// 每种策略一个客户端，按需创建；记住每个 URL 上次成功的策略
#[derive(Default)]
pub struct Downloader {
    clients: Mutex<HashMap<(Strategy, bool), (Option<CoreProxy>, reqwest::Client)>>,
    last_success: Mutex<HashMap<String, Strategy>>,
}

enum Failure {
    /// 换一种策略可能成功：连接失败、超时、HTTP 错误
    Retry(String),
    /// 换策略也没用：正文过大
    Fatal(CoreError),
}

/// 收到正文时的回调：已收到的字节数、总长度（服务器声明了的话）
pub type Progress<'a> = &'a mut (dyn FnMut(u64, Option<u64>) + Send);

impl Downloader {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn download(&self, req: &Request<'_>) -> Result<Downloaded> {
        let (headers, body, strategy) = self.get(req, MAX_BODY_BYTES, &mut |_, _| {}).await?;
        tracing::info!(url = %subscription::mask_url(req.url), %strategy, bytes = body.len(), "subscription downloaded");
        let text = String::from_utf8(body)
            .map_err(|_| CoreError::new(ErrorKind::ProfileInvalid, "the subscription is not UTF-8 text"))?;
        let text = match text.strip_prefix('\u{feff}') {
            Some(rest) => rest.to_owned(),
            None => text,
        };
        Ok(parse_headers(&headers, text, strategy))
    }

    /// 下载二进制内容（内核发行包），正文超过 `limit` 字节时失败
    pub async fn download_bytes(&self, req: &Request<'_>, limit: usize, progress: Progress<'_>) -> Result<Vec<u8>> {
        self.download_bytes_via(req, limit, progress).await.map(|(body, _)| body)
    }

    /// 同 [`Self::download_bytes`]，另外返回成功的策略
    pub async fn download_bytes_via(
        &self,
        req: &Request<'_>,
        limit: usize,
        progress: Progress<'_>,
    ) -> Result<(Vec<u8>, Strategy)> {
        let (_, body, strategy) = self.get(req, limit, progress).await?;
        tracing::info!(url = %subscription::mask_url(req.url), %strategy, bytes = body.len(), "file downloaded");
        Ok((body, strategy))
    }

    /// 流式下载到指定文件并同步计算 SHA-256，返回 `(写入字节数, 小写 hex SHA-256, 成功的策略)`。
    /// 正文超过 `limit` 字节时失败；重试下一种策略时会截断并重写目标文件。
    pub async fn download_to_file(
        &self,
        req: &Request<'_>,
        dest: &Path,
        limit: u64,
        progress: Progress<'_>,
    ) -> Result<(u64, String, Strategy)> {
        let masked = subscription::mask_url(req.url);
        let mut errors = Vec::new();
        for strategy in self.order(req) {
            match self.fetch_to_file(strategy, req, dest, limit, progress).await {
                Ok((bytes, sha256)) => {
                    self.last_success.lock().insert(req.url.to_owned(), strategy);
                    tracing::info!(url = %masked, %strategy, bytes, "file downloaded to disk");
                    return Ok((bytes, sha256, strategy));
                }
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::Retry(e)) => {
                    tracing::warn!(url = %masked, %strategy, "download failed: {e}");
                    errors.push(format!("{strategy}: {e}"));
                }
            }
        }
        Err(CoreError::new(ErrorKind::Download, errors.join("; ")))
    }

    /// 按策略依次尝试，返回响应头、正文和成功的策略
    async fn get(
        &self,
        req: &Request<'_>,
        limit: usize,
        progress: Progress<'_>,
    ) -> Result<(HeaderMap, Vec<u8>, Strategy)> {
        let masked = subscription::mask_url(req.url);
        if req.accept_invalid_certs {
            tracing::warn!(url = %masked, "certificate verification is disabled for this subscription");
        }
        let mut errors = Vec::new();
        for strategy in self.order(req) {
            match self.fetch(strategy, req, limit, progress).await {
                Ok((headers, body)) => {
                    self.last_success.lock().insert(req.url.to_owned(), strategy);
                    return Ok((headers, body, strategy));
                }
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::Retry(e)) => {
                    tracing::warn!(url = %masked, %strategy, "download failed: {e}");
                    errors.push(format!("{strategy}: {e}"));
                }
            }
        }
        Err(CoreError::new(ErrorKind::Download, errors.join("; ")))
    }

    /// 上次成功的策略 → 指定的策略 → 直连 → 内核代理 → 系统代理，去掉重复和不可用的
    fn order(&self, req: &Request<'_>) -> Vec<Strategy> {
        let last = self.last_success.lock().get(req.url).copied();
        let mut order = Vec::with_capacity(Strategy::FALLBACK.len());
        for strategy in last.into_iter().chain([req.preferred]).chain(Strategy::FALLBACK) {
            let available = strategy != Strategy::CoreProxy || req.core_proxy.is_some();
            if available && !order.contains(&strategy) {
                order.push(strategy);
            }
        }
        order
    }

    fn client(&self, strategy: Strategy, req: &Request<'_>) -> Result<reqwest::Client> {
        let proxy = if strategy == Strategy::CoreProxy { req.core_proxy.clone() } else { None };
        let key = (strategy, req.accept_invalid_certs);
        let mut clients = self.clients.lock();
        if let Some((cached, client)) = clients.get(&key)
            && *cached == proxy
        {
            return Ok(client.clone());
        }
        crate::ensure_crypto_provider();
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .connect_timeout(CONNECT_TIMEOUT)
            .tls_danger_accept_invalid_certs(req.accept_invalid_certs);
        builder = match (strategy, &proxy) {
            // 不读取环境变量中的代理
            (Strategy::Direct, _) => builder.no_proxy(),
            (Strategy::CoreProxy, Some(core)) => {
                let mut p = reqwest::Proxy::all(core.url())
                    .map_err(|e| CoreError::internal(format!("invalid core proxy address: {e}")))?;
                if let Some((user, pass)) = &core.auth {
                    p = p.basic_auth(user, pass);
                }
                builder.no_proxy().proxy(p)
            }
            (Strategy::CoreProxy, None) => return Err(CoreError::internal("the core proxy is not available")),
            (Strategy::SystemProxy, _) => builder,
        };
        let client = builder
            .build()
            .map_err(|e| CoreError::internal(format!("cannot create the HTTP client: {}", describe(e))))?;
        clients.insert(key, (proxy, client.clone()));
        Ok(client)
    }

    async fn fetch(
        &self,
        strategy: Strategy,
        req: &Request<'_>,
        limit: usize,
        progress: Progress<'_>,
    ) -> Result<(HeaderMap, Vec<u8>), Failure> {
        let client = self.client(strategy, req).map_err(Failure::Fatal)?;
        let user_agent = match req.user_agent.map(str::trim).filter(|ua| !ua.is_empty()) {
            Some(ua) => ua.to_owned(),
            None => subscription::default_user_agent(),
        };
        let user_agent = HeaderValue::from_str(&user_agent).map_err(|_| {
            Failure::Fatal(CoreError::new(ErrorKind::Download, "the User-Agent contains invalid characters"))
        })?;
        let retry = |e: reqwest::Error| {
            if e.is_timeout() {
                Failure::Retry(format!("timed out after {} s", req.timeout.as_secs()))
            } else {
                Failure::Retry(describe(e))
            }
        };
        let mut response =
            client.get(req.url).header(USER_AGENT, user_agent).timeout(req.timeout).send().await.map_err(retry)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Failure::Retry(format!("HTTP {status}")));
        }
        let too_large = || {
            Failure::Fatal(CoreError::new(
                ErrorKind::Download,
                format!("the response is larger than {} MiB", limit >> 20),
            ))
        };
        let total = response.content_length();
        if total.is_some_and(|len| len > limit as u64) {
            return Err(too_large());
        }
        let headers = response.headers().clone();
        let mut body = Vec::new();
        progress(0, total);
        while let Some(chunk) = response.chunk().await.map_err(retry)? {
            if body.len() + chunk.len() > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
            progress(body.len() as u64, total);
        }
        Ok((headers, body))
    }

    async fn fetch_to_file(
        &self,
        strategy: Strategy,
        req: &Request<'_>,
        dest: &Path,
        limit: u64,
        progress: Progress<'_>,
    ) -> Result<(u64, String), Failure> {
        let client = self.client(strategy, req).map_err(Failure::Fatal)?;
        let user_agent = match req.user_agent.map(str::trim).filter(|ua| !ua.is_empty()) {
            Some(ua) => ua.to_owned(),
            None => subscription::default_user_agent(),
        };
        let user_agent = HeaderValue::from_str(&user_agent).map_err(|_| {
            Failure::Fatal(CoreError::new(ErrorKind::Download, "the User-Agent contains invalid characters"))
        })?;
        let retry = |e: reqwest::Error| {
            if e.is_timeout() {
                Failure::Retry(format!("timed out after {} s", req.timeout.as_secs()))
            } else {
                Failure::Retry(describe(e))
            }
        };
        let mut response =
            client.get(req.url).header(USER_AGENT, user_agent).timeout(req.timeout).send().await.map_err(retry)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Failure::Retry(format!("HTTP {status}")));
        }
        let too_large = || {
            Failure::Fatal(CoreError::new(
                ErrorKind::Download,
                format!("the response is larger than {} MiB", limit >> 20),
            ))
        };
        let total = response.content_length();
        if total.is_some_and(|len| len > limit) {
            return Err(too_large());
        }
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| Failure::Fatal(CoreError::from(e).context(format!("creating {}", dest.display()))))?;
        let mut hasher = Sha256::new();
        let mut written: u64 = 0;
        progress(0, total);
        while let Some(chunk) = response.chunk().await.map_err(retry)? {
            let next = written.saturating_add(chunk.len() as u64);
            if next > limit {
                return Err(too_large());
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| Failure::Fatal(CoreError::from(e).context(format!("writing {}", dest.display()))))?;
            hasher.update(&chunk);
            written = next;
            progress(written, total);
        }
        file.flush()
            .await
            .map_err(|e| Failure::Fatal(CoreError::from(e).context(format!("flushing {}", dest.display()))))?;
        Ok((written, hex::encode(hasher.finalize())))
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<std::borrow::Cow<'a, str>> {
    // 文件名等可能是未转义的 UTF-8
    headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()))
}

fn parse_headers(headers: &HeaderMap, text: String, strategy: Strategy) -> Downloaded {
    let usage = headers
        .iter()
        .find(|(name, _)| subscription::is_userinfo_header(name.as_str()))
        .map(|(_, value)| subscription::parse_userinfo(&String::from_utf8_lossy(value.as_bytes())));
    Downloaded {
        text,
        usage,
        file_name: header(headers, CONTENT_DISPOSITION.as_str())
            .and_then(|v| subscription::parse_content_disposition(&v)),
        update_interval: header(headers, "profile-update-interval")
            .and_then(|v| subscription::parse_update_interval(&v)),
        home: header(headers, "profile-web-page-url").and_then(|v| subscription::parse_web_page_url(&v)),
        strategy,
    }
}

/// reqwest 的错误信息本身很简略，原因在 source 链里。去掉 URL，避免令牌进入日志和界面。
pub(crate) fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// 极简的 HTTP 服务：每个连接读一个请求头，用 `respond` 的结果应答后关闭。
    /// 也能充当 HTTP 代理（收到的是 `GET http://… HTTP/1.1`）。
    pub(crate) async fn serve(
        respond: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let respond = respond.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let response = respond(&head);
                    log.lock().push(head);
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, seen)
    }

    pub(crate) fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n", body.len());
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        let mut out = out.into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn request<'a>(url: &'a str, core_proxy: Option<CoreProxy>) -> Request<'a> {
        Request {
            url,
            user_agent: None,
            timeout: Duration::from_secs(5),
            accept_invalid_certs: false,
            preferred: Strategy::Direct,
            core_proxy,
        }
    }

    #[tokio::test]
    async fn headers_redirects_and_bom() {
        let (addr, seen) = serve(|head| {
            if head.starts_with("GET /old") {
                response("302 Found", &[("location", "/sub?token=secret")], b"")
            } else {
                response(
                    "200 OK",
                    &[
                        ("x-subscription-userinfo", "upload=1; download=2; total=30; expire=0"),
                        ("content-disposition", "attachment; filename*=UTF-8''%E6%9C%BA%E5%9C%BA.yaml"),
                        ("profile-update-interval", "12"),
                        ("profile-web-page-url", "https://panel.example"),
                    ],
                    "\u{feff}proxies: []\n".as_bytes(),
                )
            }
        })
        .await;
        let url = format!("http://{addr}/old");
        let downloader = Downloader::new();
        let d = downloader.download(&request(&url, None)).await.unwrap();
        assert_eq!(d.text, "proxies: []\n");
        assert_eq!(d.usage.unwrap().used(), 3);
        assert_eq!(d.file_name.as_deref(), Some("机场"));
        assert_eq!(d.update_interval, Some(720));
        assert_eq!(d.home.as_deref(), Some("https://panel.example"));
        assert_eq!(d.strategy, Strategy::Direct);
        let seen = seen.lock();
        assert_eq!(seen.len(), 2);
        let ua = subscription::default_user_agent().to_ascii_lowercase();
        assert!(seen[1].to_ascii_lowercase().contains(&format!("user-agent: {ua}")), "{}", seen[1]);
    }

    #[tokio::test]
    async fn falls_back_and_remembers() {
        let (origin, _) = serve(|_| response("503 Service Unavailable", &[], b"")).await;
        let (proxy, seen) = serve(|_| response("200 OK", &[], b"proxies: []\n")).await;
        let core = CoreProxy { host: proxy.ip(), port: proxy.port(), auth: Some(("u".into(), "p".into())) };
        let url = format!("http://{origin}/sub");
        let downloader = Downloader::new();

        // 内核没有运行：只剩直连和系统代理，直连失败后不会用内核代理
        assert_eq!(downloader.order(&request(&url, None)), [Strategy::Direct, Strategy::SystemProxy]);

        let d = downloader.download(&request(&url, Some(core.clone()))).await.unwrap();
        assert_eq!(d.strategy, Strategy::CoreProxy);
        let head = seen.lock()[0].clone();
        assert!(head.starts_with(&format!("GET {url} ")), "{head}");
        assert!(head.to_ascii_lowercase().contains("proxy-authorization: basic dtpw"), "{head}");

        // 下次先用上次成功的策略
        let order = downloader.order(&request(&url, Some(core.clone())));
        assert_eq!(order, [Strategy::CoreProxy, Strategy::Direct, Strategy::SystemProxy]);
        let mut req = request(&url, Some(core));
        req.preferred = Strategy::SystemProxy;
        assert_eq!(downloader.order(&req), [Strategy::CoreProxy, Strategy::SystemProxy, Strategy::Direct]);
    }

    #[tokio::test]
    async fn size_limit_and_encoding() {
        let big = MAX_BODY_BYTES + 1;
        let (addr, _) = serve(move |head| {
            if head.starts_with("GET /declared") {
                format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {big}\r\n\r\n").into_bytes()
            } else if head.starts_with("GET /streamed") {
                // 不声明长度，读到上限时中止
                let mut out = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
                out.resize(out.len() + big, b'a');
                out
            } else {
                response("200 OK", &[], &[0xff, 0xfe, 0x00])
            }
        })
        .await;
        let downloader = Downloader::new();
        for path in ["declared", "streamed"] {
            let url = format!("http://{addr}/{path}");
            let e = downloader.download(&request(&url, None)).await.unwrap_err();
            assert_eq!(e.kind, ErrorKind::Download, "{path}");
            assert!(e.detail.contains("32 MiB"), "{e}");
        }
        let url = format!("http://{addr}/binary");
        let e = downloader.download(&request(&url, None)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ProfileInvalid);
    }

    #[test]
    fn core_proxy_address() {
        let config = |text: &str| {
            let config = cm_config::yaml::parse_mapping(text).unwrap();
            RuntimeConfig {
                yaml: String::new(),
                config,
                exists_keys: Default::default(),
                chain_logs: Default::default(),
                discarded_keys: Vec::new(),
                warnings: Vec::new(),
                dns_override: cm_config::enhance::DnsOverrideState::Disabled,
                profile_uid: None,
                generated_at: std::time::SystemTime::now(),
                fingerprint: String::new(),
                tun_forced_off: false,
            }
        };
        let p = CoreProxy::from_config(&config("mixed-port: 7897\nallow-lan: true\nbind-address: '*'\n")).unwrap();
        assert_eq!((p.url(), p.auth), ("http://127.0.0.1:7897".to_owned(), None));
        let p = CoreProxy::from_config(&config(
            "port: 8080\nallow-lan: true\nbind-address: '::1'\nauthentication: ['a:b:c']\n",
        ))
        .unwrap();
        assert_eq!((p.url(), p.auth), ("http://[::1]:8080".to_owned(), Some(("a".into(), "b:c".into()))));
        assert!(CoreProxy::from_config(&config("socks-port: 7891\n")).is_none());
    }

    #[test]
    fn builds_github_mirror_candidates() {
        let mirrors = default_github_mirrors();
        let gh = "https://github.com/msojocs/clash-maid/releases/latest/download/latest.json";
        let list = github_mirror_candidates(gh, &mirrors, 0);
        assert_eq!(list.len(), 1 + GITHUB_MIRRORS.len());
        assert_eq!(list[0], (0, gh.to_owned()));
        assert_eq!(list[1], (1, format!("{}/{gh}", GITHUB_MIRRORS[0])));

        // 记住的上次成功镜像排在第一位
        let preferred = github_mirror_candidates(gh, &mirrors, 2);
        assert_eq!(preferred[0].0, 2);
        assert_eq!(preferred[1].0, 0);

        // 非 GitHub 地址不拼外部镜像，但允许本地环回镜像（测试用）
        let local = "http://127.0.0.1:9999/latest.json";
        assert_eq!(github_mirror_candidates(local, &mirrors, 0), vec![(0, local.to_owned())]);
        let test_mirrors = vec!["http://127.0.0.1:8888/".to_owned()];
        assert_eq!(
            github_mirror_candidates(local, &test_mirrors, 0),
            vec![(0, local.to_owned()), (1, format!("http://127.0.0.1:8888/{local}"))]
        );
    }
}
