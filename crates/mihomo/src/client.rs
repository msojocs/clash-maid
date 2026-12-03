use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use bytes::Bytes;
use reqwest::{Method, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::model::{Providers, Rules};
use crate::ws::{self, EventStream};
use crate::{
    ClashConfigs, ConnectionsSnapshot, Delay, Endpoint, LogLevel, LogMessage, Memory, MihomoError, Proxies, Proxy,
    ProxyProvider, Result, Rule, RuleProvider, Traffic, Version,
};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 重载配置时 mihomo 会同步加载 provider，可能很慢
const RELOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Geo 数据库更新、provider 更新与健康检查都要下载或逐个测速
const SLOW_TIMEOUT: Duration = Duration::from_secs(120);
/// `/proxies/{name}/delay` 的 timeout 参数按 int16 解析
const MAX_PROXY_DELAY_TIMEOUT_MS: u128 = i16::MAX as u128;
/// Windows 命名管道并发建连时服务端尚未准备好下一个实例（ERROR_PIPE_BUSY）的重试参数
#[cfg(windows)]
const PIPE_BUSY_LIMIT: Duration = Duration::from_secs(1);
#[cfg(windows)]
const PIPE_BUSY_INITIAL_DELAY: Duration = Duration::from_millis(5);
#[cfg(windows)]
const PIPE_BUSY_MAX_DELAY: Duration = Duration::from_millis(50);

/// 一次延迟测试的参数
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayTest {
    pub url: String,
    pub timeout: Duration,
    /// 期望的状态码范围，例如 `204` 或 `200-299`；None 表示任意状态码
    pub expected: Option<String>,
}

impl DelayTest {
    pub fn new(url: impl Into<String>, timeout: Duration) -> Self {
        Self { url: url.into(), timeout, expected: None }
    }

    fn query(&self, max_timeout_ms: u128) -> Vec<(&'static str, String)> {
        let timeout = self.timeout.as_millis().clamp(1, max_timeout_ms);
        let mut q = vec![("url", self.url.clone()), ("timeout", timeout.to_string())];
        if let Some(expected) = self.expected.as_ref().filter(|e| !e.is_empty()) {
            q.push(("expected", expected.clone()));
        }
        q
    }

    /// 给 HTTP 请求留出比测试超时多一点的余量
    fn request_timeout(&self) -> Duration {
        self.timeout + Duration::from_secs(2)
    }
}

/// mihomo 控制器客户端。clone 开销很小，内部共享同一个连接池。
///
/// 所有克隆（包括 [`timed`](Self::timed) 派生的客户端）共享同一个控制器地址，
/// [`retarget`](Self::retarget) 之后一起指向新地址：服务模式下控制器地址由服务决定。
#[derive(Clone)]
pub struct MihomoClient {
    target: Arc<ArcSwap<Target>>,
    timeout: Duration,
}

struct Target {
    http: reqwest::Client,
    endpoint: Endpoint,
    base: Url,
}

impl Target {
    fn new(endpoint: Endpoint) -> Result<Self> {
        let builder = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(30))
            .user_agent(concat!("clash-maid/", env!("CARGO_PKG_VERSION")));
        let builder = match &endpoint {
            #[cfg(unix)]
            Endpoint::Unix(path) => builder.unix_socket(path.clone()),
            #[cfg(windows)]
            Endpoint::Pipe(name) => builder.windows_named_pipe(name.clone()),
            Endpoint::Tcp { .. } => builder,
        };
        let http = builder.build()?;
        let base = endpoint.http_base();
        Ok(Self { http, endpoint, base })
    }

    /// 拼接路径。每一段都单独做百分号编码，组名和节点名里可能有 `/`、空格或 emoji。
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("controller base url can be a base").pop_if_empty().extend(segments);
        url
    }
}

impl std::fmt::Debug for MihomoClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MihomoClient")
            .field("endpoint", &self.target.load().endpoint)
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

#[derive(Deserialize)]
struct DelayBody {
    delay: u32,
}

impl MihomoClient {
    pub fn new(endpoint: Endpoint) -> Result<Self> {
        Self::with_timeout(endpoint, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(endpoint: Endpoint, timeout: Duration) -> Result<Self> {
        Ok(Self { target: Arc::new(ArcSwap::from_pointee(Target::new(endpoint)?)), timeout })
    }

    /// 默认超时不同、地址始终相同的客户端
    pub fn timed(&self, timeout: Duration) -> Self {
        Self { target: self.target.clone(), timeout }
    }

    pub fn endpoint(&self) -> Endpoint {
        self.target.load().endpoint.clone()
    }

    /// 改连另一个控制器。已经建立的 WebSocket 不受影响，由调用方重连
    pub fn retarget(&self, endpoint: Endpoint) -> Result<()> {
        if self.target.load().endpoint != endpoint {
            self.target.store(Arc::new(Target::new(endpoint)?));
        }
        Ok(())
    }

    #[cfg(test)]
    fn url(&self, segments: &[&str]) -> Url {
        self.target.load().url(segments)
    }

    fn request(&self, method: Method, segments: &[&str]) -> RequestBuilder {
        let target = self.target.load();
        let mut req = target.http.request(method, target.url(segments)).timeout(self.timeout);
        if let Some(secret) = target.endpoint.secret() {
            req = req.bearer_auth(secret);
        }
        req
    }

    async fn send(req: RequestBuilder) -> Result<Bytes> {
        let resp = Self::execute(req).await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if status.is_success() {
            return Ok(body);
        }
        let message = serde_json::from_slice::<ApiError>(&body)
            .map(|e| e.message)
            .unwrap_or_else(|_| String::from_utf8_lossy(&body).trim().to_owned());
        Err(MihomoError::Api { status: status.as_u16(), message })
    }

    /// 发送请求；Windows 上并发打开命名管道可能遇到 ERROR_PIPE_BUSY（连接尚未建立、未发出任何字节），退避重试
    async fn execute(req: RequestBuilder) -> reqwest::Result<reqwest::Response> {
        #[cfg(windows)]
        {
            let mut deadline = None;
            let mut delay = PIPE_BUSY_INITIAL_DELAY;
            let mut req = req;
            loop {
                let retry = req.try_clone();
                match req.send().await {
                    Ok(resp) => return Ok(resp),
                    Err(err) if is_pipe_busy(&err) => {
                        let deadline = *deadline.get_or_insert_with(|| tokio::time::Instant::now() + PIPE_BUSY_LIMIT);
                        let Some(next) = retry else {
                            return Err(err);
                        };
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            return Err(err);
                        }
                        tokio::time::sleep(delay.min(deadline - now)).await;
                        delay = (delay * 2).min(PIPE_BUSY_MAX_DELAY);
                        req = next;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        #[cfg(not(windows))]
        {
            req.send().await
        }
    }

    async fn json<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
        let body = Self::send(req).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    async fn empty(req: RequestBuilder) -> Result<()> {
        Self::send(req).await.map(drop)
    }

    // ---- 基础 ----

    pub async fn version(&self) -> Result<Version> {
        Self::json(self.request(Method::GET, &["version"])).await
    }

    pub async fn configs(&self) -> Result<ClashConfigs> {
        Self::json(self.request(Method::GET, &["configs"])).await
    }

    /// 热修改部分运行时字段（mode、log-level、allow-lan、端口等）
    pub async fn patch_configs(&self, patch: &serde_json::Value) -> Result<()> {
        Self::empty(self.request(Method::PATCH, &["configs"]).json(patch)).await
    }

    /// 让内核从文件重新加载配置。路径必须在内核的 home 目录或 `SAFE_PATHS` 内。
    pub async fn reload_configs(&self, path: &Path, force: bool) -> Result<()> {
        let body = serde_json::json!({ "path": path.to_string_lossy(), "payload": "" });
        let req =
            self.request(Method::PUT, &["configs"]).query(&[("force", force)]).json(&body).timeout(RELOAD_TIMEOUT);
        Self::empty(req).await
    }

    pub async fn restart(&self) -> Result<()> {
        Self::empty(self.request(Method::POST, &["restart"])).await
    }

    // ---- 代理 ----

    pub async fn proxies(&self) -> Result<HashMap<String, Proxy>> {
        let resp: Proxies = Self::json(self.request(Method::GET, &["proxies"])).await?;
        Ok(resp.proxies)
    }

    pub async fn proxy(&self, name: &str) -> Result<Proxy> {
        Self::json(self.request(Method::GET, &["proxies", name])).await
    }

    pub async fn select(&self, group: &str, name: &str) -> Result<()> {
        let req = self.request(Method::PUT, &["proxies", group]).json(&serde_json::json!({ "name": name }));
        Self::empty(req).await
    }

    /// 解除 URLTest / Fallback 组的手动固定
    pub async fn unfix(&self, group: &str) -> Result<()> {
        Self::empty(self.request(Method::DELETE, &["proxies", group])).await
    }

    pub async fn proxy_delay(&self, name: &str, test: &DelayTest) -> Result<Delay> {
        let req = self
            .request(Method::GET, &["proxies", name, "delay"])
            .query(&test.query(MAX_PROXY_DELAY_TIMEOUT_MS))
            .timeout(test.request_timeout());
        delay_result(Self::send(req).await)
    }

    /// 测试整个组。mihomo 会借此重新为 URLTest / Fallback 选择节点。只返回测试成功的成员。
    pub async fn group_delay(&self, group: &str, test: &DelayTest) -> Result<HashMap<String, u32>> {
        let req = self
            .request(Method::GET, &["group", group, "delay"])
            .query(&test.query(u32::MAX as u128))
            .timeout(test.request_timeout());
        Self::json(req).await
    }

    // ---- Provider ----

    pub async fn proxy_providers(&self) -> Result<HashMap<String, ProxyProvider>> {
        let resp: Providers<ProxyProvider> = Self::json(self.request(Method::GET, &["providers", "proxies"])).await?;
        Ok(resp.providers)
    }

    pub async fn update_proxy_provider(&self, name: &str) -> Result<()> {
        let req = self.request(Method::PUT, &["providers", "proxies", name]).timeout(SLOW_TIMEOUT);
        Self::empty(req).await
    }

    /// 对 provider 的全部节点做健康检查，完成后才返回
    pub async fn healthcheck_provider(&self, name: &str) -> Result<()> {
        let req = self.request(Method::GET, &["providers", "proxies", name, "healthcheck"]).timeout(SLOW_TIMEOUT);
        Self::empty(req).await
    }

    pub async fn provider_proxy_delay(&self, provider: &str, name: &str, test: &DelayTest) -> Result<Delay> {
        let req = self
            .request(Method::GET, &["providers", "proxies", provider, name, "healthcheck"])
            .query(&test.query(MAX_PROXY_DELAY_TIMEOUT_MS))
            .timeout(test.request_timeout());
        delay_result(Self::send(req).await)
    }

    pub async fn rule_providers(&self) -> Result<HashMap<String, RuleProvider>> {
        let resp: Providers<RuleProvider> = Self::json(self.request(Method::GET, &["providers", "rules"])).await?;
        Ok(resp.providers)
    }

    pub async fn update_rule_provider(&self, name: &str) -> Result<()> {
        let req = self.request(Method::PUT, &["providers", "rules", name]).timeout(SLOW_TIMEOUT);
        Self::empty(req).await
    }

    // ---- 规则 ----

    pub async fn rules(&self) -> Result<Vec<Rule>> {
        let resp: Rules = Self::json(self.request(Method::GET, &["rules"])).await?;
        Ok(resp.rules)
    }

    /// 临时停用或恢复规则，`(规则序号, 是否停用)`。只影响当前运行的内核，重载后失效。
    pub async fn disable_rules(&self, changes: &[(usize, bool)]) -> Result<()> {
        let body: BTreeMap<String, bool> = changes.iter().map(|(i, d)| (i.to_string(), *d)).collect();
        Self::empty(self.request(Method::PATCH, &["rules", "disable"]).json(&body)).await
    }

    // ---- 连接 ----

    pub async fn connections(&self) -> Result<ConnectionsSnapshot> {
        Self::json(self.request(Method::GET, &["connections"])).await
    }

    pub async fn close_connection(&self, id: &str) -> Result<()> {
        Self::empty(self.request(Method::DELETE, &["connections", id])).await
    }

    pub async fn close_all_connections(&self) -> Result<()> {
        Self::empty(self.request(Method::DELETE, &["connections"])).await
    }

    // ---- DNS / 缓存 / Geo ----

    /// 通过内核的 DNS 解析，返回 mihomo 原样的应答（`Status`、`Answer` 等）
    pub async fn dns_query(&self, name: &str, record_type: &str) -> Result<serde_json::Value> {
        let req = self.request(Method::GET, &["dns", "query"]).query(&[("name", name), ("type", record_type)]);
        Self::json(req).await
    }

    pub async fn flush_fakeip(&self) -> Result<()> {
        Self::empty(self.request(Method::POST, &["cache", "fakeip", "flush"])).await
    }

    pub async fn flush_dns(&self) -> Result<()> {
        Self::empty(self.request(Method::POST, &["cache", "dns", "flush"])).await
    }

    pub async fn update_geo(&self) -> Result<()> {
        let req = self.request(Method::POST, &["configs", "geo"]).timeout(SLOW_TIMEOUT);
        Self::empty(req).await
    }

    // ---- 流 ----

    /// 地址和 URL 取自同一个目标，不会在 [`retarget`](Self::retarget) 的间隙里错配
    async fn stream<T: DeserializeOwned + Send + 'static>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<EventStream<T>> {
        let (endpoint, url) = {
            let target = self.target.load();
            let mut url = target.url(segments);
            if !query.is_empty() {
                url.query_pairs_mut().extend_pairs(query);
            }
            (target.endpoint.clone(), url)
        };
        let ws = ws::connect(&endpoint, url, self.timeout).await?;
        Ok(ws::json_stream(ws))
    }

    /// 每秒一条
    pub async fn traffic(&self) -> Result<EventStream<Traffic>> {
        self.stream(&["traffic"], &[]).await
    }

    /// 每秒一条；mihomo 发送的第一条固定为 0
    pub async fn memory(&self) -> Result<EventStream<Memory>> {
        self.stream(&["memory"], &[]).await
    }

    pub async fn connections_stream(&self, interval: Duration) -> Result<EventStream<ConnectionsSnapshot>> {
        let interval = interval.as_millis().max(1).to_string();
        self.stream(&["connections"], &[("interval", &interval)]).await
    }

    /// 只推送不低于 `level` 的日志
    pub async fn logs(&self, level: LogLevel) -> Result<EventStream<LogMessage>> {
        self.stream(&["logs"], &[("level", level.as_str())]).await
    }
}

/// 沿错误链查找 Windows 命名管道忙碌错误（`ERROR_PIPE_BUSY = 231`）
#[cfg(windows)]
fn is_pipe_busy(err: &reqwest::Error) -> bool {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && io.raw_os_error() == Some(ERROR_PIPE_BUSY)
        {
            return true;
        }
        source = cause.source();
    }
    false
}

/// 超时（504）和测试失败（503）是正常的测试结果；客户端自己的请求超时也视为超时
fn delay_result(resp: Result<Bytes>) -> Result<Delay> {
    match resp {
        Ok(body) => Ok(Delay::Ms(serde_json::from_slice::<DelayBody>(&body)?.delay)),
        Err(MihomoError::Api { status: 504, .. }) => Ok(Delay::Timeout),
        Err(MihomoError::Api { status: 503, message }) => Ok(Delay::Failed(message)),
        Err(MihomoError::Http(e)) if e.is_timeout() => Ok(Delay::Timeout),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp_client(base: &str) -> MihomoClient {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let base = Url::parse(base).unwrap();
        MihomoClient::new(Endpoint::Tcp { base, secret: None }).unwrap()
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        let c = tcp_client("http://127.0.0.1:9097");
        let url = c.url(&["proxies", "🚀 节点/选择 100%", "delay"]);
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:9097/proxies/%F0%9F%9A%80%20%E8%8A%82%E7%82%B9%2F%E9%80%89%E6%8B%A9%20100%25/delay"
        );
        let segs: Vec<_> = url.path_segments().unwrap().collect();
        assert_eq!(segs.len(), 3);
    }

    #[test]
    fn base_with_prefix_path() {
        let c = tcp_client("http://example.com/api/");
        assert_eq!(c.url(&["version"]).as_str(), "http://example.com/api/version");
        let c = tcp_client("http://example.com/api");
        assert_eq!(c.url(&["version"]).as_str(), "http://example.com/api/version");
    }

    #[test]
    fn clones_follow_retarget() {
        let c = tcp_client("http://127.0.0.1:9097");
        let quick = c.timed(Duration::from_secs(1));
        let other = Endpoint::Tcp { base: Url::parse("http://127.0.0.1:9098").unwrap(), secret: None };
        c.retarget(other.clone()).unwrap();
        assert_eq!(quick.endpoint(), other);
        assert_eq!(quick.url(&["version"]).as_str(), "http://127.0.0.1:9098/version");
        assert_eq!(quick.timeout, Duration::from_secs(1));
    }

    #[test]
    fn delay_query() {
        let mut t = DelayTest::new("https://example.com/204", Duration::from_secs(60));
        let q = t.query(MAX_PROXY_DELAY_TIMEOUT_MS);
        assert_eq!(q[1], ("timeout", "32767".to_owned()));
        assert_eq!(q.len(), 2);
        t.expected = Some("204".into());
        t.timeout = Duration::from_millis(1500);
        let q = t.query(MAX_PROXY_DELAY_TIMEOUT_MS);
        assert_eq!(q[1], ("timeout", "1500".to_owned()));
        assert_eq!(q[2], ("expected", "204".to_owned()));
    }

    #[test]
    fn delay_mapping() {
        let ok = delay_result(Ok(Bytes::from_static(br#"{"delay":123}"#))).unwrap();
        assert_eq!(ok, Delay::Ms(123));
        let timeout = delay_result(Err(MihomoError::Api { status: 504, message: "Timeout".into() })).unwrap();
        assert_eq!(timeout, Delay::Timeout);
        let failed = delay_result(Err(MihomoError::Api { status: 503, message: "dial failed".into() })).unwrap();
        assert_eq!(failed, Delay::Failed("dial failed".into()));
        let not_found = delay_result(Err(MihomoError::Api { status: 404, message: "Resource not found".into() }));
        assert!(matches!(not_found, Err(MihomoError::Api { status: 404, .. })));
    }

    #[test]
    fn endpoint_debug_hides_secret() {
        let e = Endpoint::Tcp { base: Url::parse("http://127.0.0.1:9097").unwrap(), secret: Some("hunter2".into()) };
        assert!(!format!("{e:?}").contains("hunter2"));
    }

    /// 模拟 mihomo（go-winio）单实例命名管道：第一条连接接入后延迟再建下一个实例，
    /// 并发请求必然撞上 ERROR_PIPE_BUSY，重试后应全部成功
    #[cfg(windows)]
    #[tokio::test]
    async fn retries_windows_pipe_busy_on_concurrent_requests() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::windows::named_pipe::ServerOptions;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let name = format!(r"\\.\pipe\clash-maid-test-pipe-busy-{}", std::process::id());
        let first = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        let server_name = name.clone();
        let server = tokio::spawn(async move {
            let mut pipe = first;
            let mut handlers = Vec::new();
            for i in 0..2 {
                pipe.connect().await.unwrap();
                let mut current = pipe;
                // 第一条连接处理完前保持句柄不释放，否则命名管道会从内核中消失（返回 NotFound 而非 PIPE_BUSY）
                let hold = i == 0;
                handlers.push(tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = current.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.starts_with("GET /rules ") {
                        r#"{"rules":[{"index":0,"type":"Match","payload":"","proxy":"DIRECT","size":-1}]}"#
                    } else {
                        r#"{"providers":{}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    if hold {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    current.write_all(resp.as_bytes()).await.unwrap();
                    current.flush().await.unwrap();
                }));
                if i == 0 {
                    // 刻意晚于第二个并发请求再创建下一个实例，稳定触发 ERROR_PIPE_BUSY
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    pipe = ServerOptions::new().create(&server_name).unwrap();
                } else {
                    break;
                }
            }
            for h in handlers {
                h.await.unwrap();
            }
        });

        let client = MihomoClient::new(Endpoint::Pipe(name)).unwrap();
        let (rules, providers) = futures::try_join!(client.rules(), client.rule_providers()).unwrap();
        assert_eq!(rules.len(), 1);
        assert!(providers.is_empty());
        server.await.unwrap();
    }
}
