use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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
/// 重载配置时 mihomo 会同步加载 provider，可能很慢
const RELOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// Geo 数据库更新、provider 更新与健康检查都要下载或逐个测速
const SLOW_TIMEOUT: Duration = Duration::from_secs(120);
/// `/proxies/{name}/delay` 的 timeout 参数按 int16 解析
const MAX_PROXY_DELAY_TIMEOUT_MS: u128 = i16::MAX as u128;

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
#[derive(Clone)]
pub struct MihomoClient {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    endpoint: Endpoint,
    base: Url,
    timeout: Duration,
}

impl std::fmt::Debug for MihomoClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MihomoClient")
            .field("endpoint", &self.inner.endpoint)
            .field("timeout", &self.inner.timeout)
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
        let builder = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(timeout)
            .pool_idle_timeout(Duration::from_secs(30))
            .user_agent(concat!("clash-gpui/", env!("CARGO_PKG_VERSION")));
        let builder = match &endpoint {
            #[cfg(unix)]
            Endpoint::Unix(path) => builder.unix_socket(path.clone()),
            #[cfg(windows)]
            Endpoint::Pipe(name) => builder.windows_named_pipe(name.clone()),
            Endpoint::Tcp { .. } => builder,
        };
        let http = builder.build()?;
        let base = endpoint.http_base();
        Ok(Self { inner: Arc::new(Inner { http, endpoint, base, timeout }) })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.inner.endpoint
    }

    /// 拼接路径。每一段都单独做百分号编码，组名和节点名里可能有 `/`、空格或 emoji。
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.inner.base.clone();
        url.path_segments_mut().expect("controller base url can be a base").pop_if_empty().extend(segments);
        url
    }

    fn request(&self, method: Method, segments: &[&str]) -> RequestBuilder {
        let mut req = self.inner.http.request(method, self.url(segments)).timeout(self.inner.timeout);
        if let Some(secret) = self.inner.endpoint.secret() {
            req = req.bearer_auth(secret);
        }
        req
    }

    async fn send(req: RequestBuilder) -> Result<Bytes> {
        let resp = req.send().await?;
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

    async fn stream<T: DeserializeOwned + Send + 'static>(&self, url: Url) -> Result<EventStream<T>> {
        let ws = ws::connect(&self.inner.endpoint, url, self.inner.timeout).await?;
        Ok(ws::json_stream(ws))
    }

    /// 每秒一条
    pub async fn traffic(&self) -> Result<EventStream<Traffic>> {
        self.stream(self.url(&["traffic"])).await
    }

    /// 每秒一条；mihomo 发送的第一条固定为 0
    pub async fn memory(&self) -> Result<EventStream<Memory>> {
        self.stream(self.url(&["memory"])).await
    }

    pub async fn connections_stream(&self, interval: Duration) -> Result<EventStream<ConnectionsSnapshot>> {
        let mut url = self.url(&["connections"]);
        url.query_pairs_mut().append_pair("interval", &interval.as_millis().max(1).to_string());
        self.stream(url).await
    }

    /// 只推送不低于 `level` 的日志
    pub async fn logs(&self, level: LogLevel) -> Result<EventStream<LogMessage>> {
        let mut url = self.url(&["logs"]);
        url.query_pairs_mut().append_pair("level", level.as_str());
        self.stream(url).await
    }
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
}
