//! “测试”页的流媒体与 AI 服务解锁检测：经内核的代理端口向各平台发起探测请求，
//! 判断当前节点是否支持解锁以及识别到的地区。

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use cm_config::{AppSettings, ConfigStore};
use parking_lot::Mutex;
use reqwest::header::{ACCEPT_LANGUAGE, COOKIE, LOCATION, REFERER};
use reqwest::{Response, StatusCode};
use tokio::sync::watch;
use url::Url;

use crate::core::manager::RunState;
use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::download::{CoreProxy, describe};
use crate::runtime::RuntimeConfig;

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
const MAX_BODY_BYTES: usize = 2 << 20;
const MIN_TIMEOUT_MS: u64 = 10_000;

const AI_BLOCKED_REGIONS: &[&str] = &["CN", "HK", "MO", "RU", "BY", "KP", "IR", "SY", "CU", "AF", "VE"];
/// Antigravity 官方支持香港（HK），不支持中国大陆及受制裁地区
const ANTIGRAVITY_BLOCKED_REGIONS: &[&str] = &["CN", "RU", "BY", "IR", "KP", "SY", "CU"];
const TIKTOK_BLOCKED_REGIONS: &[&str] = &["CN", "HK", "MO", "IN", "RU"];
const YOUTUBE_BLOCKED_REGIONS: &[&str] = &["CN", "RU", "KP", "IR", "SY"];

/// 支持检测的流媒体与 AI 服务（顺序参考 Clash Verge Rev 解锁测试页，另含 Antigravity）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UnlockService {
    BilibiliMainland,
    BilibiliHkMoTw,
    Antigravity,
    BahamutAnime,
    ChatGptWeb,
    Claude,
    DisneyPlus,
    Gemini,
    MuseAi,
    Netflix,
    PrimeVideo,
    Spotify,
    TikTok,
    YouTubePremium,
}

impl UnlockService {
    pub const ALL: [Self; 14] = [
        Self::BilibiliMainland,
        Self::BilibiliHkMoTw,
        Self::Antigravity,
        Self::BahamutAnime,
        Self::ChatGptWeb,
        Self::Claude,
        Self::DisneyPlus,
        Self::Gemini,
        Self::MuseAi,
        Self::Netflix,
        Self::PrimeVideo,
        Self::Spotify,
        Self::TikTok,
        Self::YouTubePremium,
    ];

    /// 用于元素 ID 与国际化键的稳定标识
    pub const fn id(self) -> &'static str {
        match self {
            Self::BilibiliMainland => "bilibili_mainland",
            Self::BilibiliHkMoTw => "bilibili_hkmotw",
            Self::Antigravity => "antigravity",
            Self::BahamutAnime => "bahamut_anime",
            Self::ChatGptWeb => "chatgpt_web",
            Self::Claude => "claude",
            Self::DisneyPlus => "disney_plus",
            Self::Gemini => "gemini",
            Self::MuseAi => "muse_ai",
            Self::Netflix => "netflix",
            Self::PrimeVideo => "prime_video",
            Self::Spotify => "spotify",
            Self::TikTok => "tiktok",
            Self::YouTubePremium => "youtube_premium",
        }
    }
}

/// 单项服务的解锁状态
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnlockStatus {
    /// 正在检测
    Testing,
    /// 支持解锁
    Supported { region: Option<String> },
    /// 仅支持自制剧（如 Netflix Originals Only）
    OriginalsOnly { region: Option<String> },
    /// 地区不支持或被拒绝访问
    Unsupported { region: Option<String> },
    /// 触发人机验证 / 风控网关（如 Cloudflare / AYMH）
    Risky { region: Option<String> },
    /// 请求超时
    Timeout,
    /// 检测失败（网络错误或响应异常）
    Failed(String),
}

/// 单项服务的检测结果
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlockResult {
    pub status: UnlockStatus,
    pub checked_at: Option<SystemTime>,
}

impl UnlockResult {
    pub fn testing() -> Self {
        Self { status: UnlockStatus::Testing, checked_at: None }
    }

    pub fn completed(status: UnlockStatus) -> Self {
        Self { status, checked_at: Some(SystemTime::now()) }
    }
}

pub struct UnlockDeps {
    pub core: watch::Receiver<Arc<RunState>>,
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    pub settings: Arc<ConfigStore<AppSettings>>,
}

#[derive(Clone)]
pub struct UnlockTester {
    inner: Arc<Inner>,
}

struct Inner {
    deps: UnlockDeps,
    /// 代理地址不变时复用客户端
    clients: Mutex<Option<(CoreProxy, Clients)>>,
}

#[derive(Clone)]
struct Clients {
    no_redirect: reqwest::Client,
    follow: reqwest::Client,
}

struct Endpoints {
    bilibili_mainland: String,
    bilibili_hkmotw: String,
    antigravity_web: String,
    antigravity_api: String,
    bahamut_device: String,
    bahamut_token: String,
    chatgpt_trace: String,
    chatgpt_web: String,
    claude_trace: String,
    claude_web: String,
    disney_plus: String,
    gemini: String,
    muse_ai: String,
    netflix_non_original: String,
    netflix_original: String,
    prime_video: String,
    spotify: String,
    tiktok: String,
    youtube_premium: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            bilibili_mainland: "https://api.bilibili.com/pgc/player/web/playurl?avid=82846771&qn=0&type=&otype=json&ep_id=307247&fourk=1&fnver=0&fnval=16&session=0&module=bangumi".into(),
            bilibili_hkmotw: "https://api.bilibili.com/pgc/player/web/playurl?avid=18281381&cid=29892777&qn=0&type=&otype=json&ep_id=183799&fourk=1&fnver=0&fnval=16&session=0&module=bangumi".into(),
            antigravity_web: "https://antigravity.google/".into(),
            antigravity_api: "https://cloudcode-pa.googleapis.com/".into(),
            bahamut_device: "https://ani.gamer.com.tw/ajax/getdeviceid.php".into(),
            bahamut_token: "https://ani.gamer.com.tw/ajax/token.php?adID=89422&sn=37783".into(),
            chatgpt_trace: "https://chatgpt.com/cdn-cgi/trace".into(),
            chatgpt_web: "https://chatgpt.com/".into(),
            claude_trace: "https://claude.ai/cdn-cgi/trace".into(),
            claude_web: "https://claude.ai/".into(),
            disney_plus: "https://www.disneyplus.com/".into(),
            gemini: "https://gemini.google.com/".into(),
            muse_ai: "https://muse.ai/".into(),
            netflix_non_original: "https://www.netflix.com/title/70143836".into(),
            netflix_original: "https://www.netflix.com/title/80018499".into(),
            prime_video: "https://www.primevideo.com/".into(),
            spotify: "https://www.spotify.com/".into(),
            tiktok: "https://www.tiktok.com/".into(),
            youtube_premium: "https://www.youtube.com/premium".into(),
        }
    }
}

impl UnlockTester {
    pub fn new(deps: UnlockDeps) -> Self {
        Self { inner: Arc::new(Inner { deps, clients: Mutex::new(None) }) }
    }

    /// 经内核代理端口检测单项服务的解锁状态。内核没有运行时返回 `CoreNotRunning`。
    pub async fn check(&self, service: UnlockService) -> Result<UnlockResult> {
        let clients = self.clients().inspect_err(|e| {
            tracing::warn!(?service, "unlock check skipped: {e}");
        })?;
        let timeout_ms = u64::from(self.inner.deps.settings.get().latency.timeout_ms).max(MIN_TIMEOUT_MS);
        let timeout = Duration::from_millis(timeout_ms);
        tracing::debug!(?service, timeout_ms, "unlock check started");
        let started = Instant::now();
        let status = check_service(&clients, service, &Endpoints::default(), timeout).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match &status {
            UnlockStatus::Failed(_) | UnlockStatus::Timeout => {
                tracing::warn!(?service, elapsed_ms, ?status, "unlock check finished");
            }
            _ => {
                tracing::info!(?service, elapsed_ms, ?status, "unlock check finished");
            }
        }
        Ok(UnlockResult::completed(status))
    }

    fn clients(&self) -> Result<Clients> {
        let deps = &self.inner.deps;
        if !deps.core.borrow().core.is_running() {
            return Err(CoreError::new(ErrorKind::CoreNotRunning, "the core is not running"));
        }
        let config = deps.config.borrow().clone();
        let Some(proxy) = config.as_deref().and_then(CoreProxy::from_config) else {
            return Err(CoreError::new(ErrorKind::Unsupported, "the mixed and HTTP ports are both disabled"));
        };
        let mut cached = self.inner.clients.lock();
        if let Some((p, clients)) = &*cached
            && *p == proxy
        {
            return Ok(clients.clone());
        }
        let clients = build_clients(&proxy)?;
        *cached = Some((proxy, clients.clone()));
        Ok(clients)
    }
}

fn build_clients(proxy: &CoreProxy) -> Result<Clients> {
    crate::ensure_crypto_provider();
    let make = |policy: reqwest::redirect::Policy| -> Result<reqwest::Client> {
        let mut p = reqwest::Proxy::all(proxy.url())
            .map_err(|e| CoreError::internal(format!("invalid core proxy address: {e}")))?;
        if let Some((user, pass)) = &proxy.auth {
            p = p.basic_auth(user, pass);
        }
        reqwest::Client::builder()
            .no_proxy()
            .proxy(p)
            .user_agent(USER_AGENT)
            .redirect(policy)
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| CoreError::internal(format!("cannot create the HTTP client: {}", describe(e))))
    };
    Ok(Clients {
        no_redirect: make(reqwest::redirect::Policy::none())?,
        follow: make(reqwest::redirect::Policy::limited(5))?,
    })
}

async fn check_service(
    clients: &Clients,
    service: UnlockService,
    endpoints: &Endpoints,
    timeout: Duration,
) -> UnlockStatus {
    match service {
        UnlockService::BilibiliMainland => {
            check_bilibili(&clients.follow, &endpoints.bilibili_mainland, "CN", timeout).await
        }
        UnlockService::BilibiliHkMoTw => {
            check_bilibili(&clients.follow, &endpoints.bilibili_hkmotw, "HK/MO/TW", timeout).await
        }
        UnlockService::Antigravity => {
            check_antigravity(
                clients,
                &endpoints.antigravity_web,
                &endpoints.antigravity_api,
                &endpoints.gemini,
                timeout,
            )
            .await
        }
        UnlockService::BahamutAnime => {
            check_bahamut(&clients.follow, &endpoints.bahamut_device, &endpoints.bahamut_token, timeout).await
        }
        UnlockService::ChatGptWeb => {
            check_cf_ai(clients, &endpoints.chatgpt_trace, &endpoints.chatgpt_web, timeout).await
        }
        UnlockService::Claude => check_cf_ai(clients, &endpoints.claude_trace, &endpoints.claude_web, timeout).await,
        UnlockService::DisneyPlus => check_disney_plus(&clients.follow, &endpoints.disney_plus, timeout).await,
        UnlockService::Gemini => check_gemini(&clients.follow, &endpoints.gemini, timeout).await,
        UnlockService::MuseAi => check_muse_ai(&clients.no_redirect, &endpoints.muse_ai, timeout).await,
        UnlockService::Netflix => {
            check_netflix(&clients.no_redirect, &endpoints.netflix_non_original, &endpoints.netflix_original, timeout)
                .await
        }
        UnlockService::PrimeVideo => check_prime_video(&clients.follow, &endpoints.prime_video, timeout).await,
        UnlockService::Spotify => check_spotify(&clients.no_redirect, &endpoints.spotify, timeout).await,
        UnlockService::TikTok => check_tiktok(&clients.follow, &endpoints.tiktok, timeout).await,
        UnlockService::YouTubePremium => {
            check_youtube_premium(&clients.follow, &endpoints.youtube_premium, timeout).await
        }
    }
}

struct PageReply {
    status: StatusCode,
    final_url: Url,
    location: Option<String>,
    cf_mitigated: Option<String>,
    body: String,
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    headers: &[(&reqwest::header::HeaderName, &str)],
    timeout: Duration,
) -> std::result::Result<PageReply, UnlockStatus> {
    let mut req = client.get(url).timeout(timeout);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let response = req.send().await.map_err(|e| {
        let status = map_reqwest_err(e);
        tracing::debug!(url, ?status, "unlock probe request failed");
        status
    })?;
    let status = response.status();
    if matches!(status, StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT) {
        tracing::debug!(url, %status, "unlock probe gateway error");
        return Err(UnlockStatus::Failed(format!("HTTP {status}")));
    }
    let final_url = response.url().clone();
    let location = header_str(&response, &LOCATION);
    let cf_mitigated = header_str(&response, &reqwest::header::HeaderName::from_static("cf-mitigated"));
    let body = read_body(response).await.map_err(|e| {
        let status = map_reqwest_err(e);
        tracing::debug!(url, ?status, "unlock probe body read failed");
        status
    })?;
    tracing::debug!(
        url,
        %status,
        %final_url,
        location = location.as_deref(),
        cf_mitigated = cf_mitigated.as_deref(),
        body_bytes = body.len(),
        "unlock probe response"
    );
    Ok(PageReply { status, final_url, location, cf_mitigated, body })
}

fn header_str(response: &Response, name: &reqwest::header::HeaderName) -> Option<String> {
    response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

async fn read_body(mut response: Response) -> reqwest::Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = MAX_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_BODY_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn map_reqwest_err(error: reqwest::Error) -> UnlockStatus {
    if error.is_timeout() { UnlockStatus::Timeout } else { UnlockStatus::Failed(describe(error)) }
}

// ---------------------------------------------------------------------------
// 各平台探测实现

async fn check_bilibili(client: &reqwest::Client, url: &str, region: &str, timeout: Duration) -> UnlockStatus {
    let reply = match fetch(client, url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&reply.body) else {
        return UnlockStatus::Failed(format!("HTTP {}", reply.status));
    };
    match json.get("code").and_then(serde_json::Value::as_i64) {
        Some(0) => UnlockStatus::Supported { region: Some(region.to_owned()) },
        Some(-10403) => UnlockStatus::Unsupported { region: None },
        Some(code) => UnlockStatus::Failed(format!("code {code}")),
        None => UnlockStatus::Failed("missing code".into()),
    }
}

/// Antigravity：结合官网与 Cloud Code API 可达性（检测 403 / UNSUPPORTED_LOCATION）
/// 以及 Google 视角下的出口地区（不支持中国大陆及受制裁地区，支持香港）综合判定
async fn check_antigravity(
    clients: &Clients,
    web_url: &str,
    api_url: &str,
    google_region_url: &str,
    timeout: Duration,
) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9"), (&COOKIE, "CONSENT=YES+cb; SOCS=CAI")];
    let web = match fetch(&clients.follow, web_url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let web_url_lower = web.final_url.as_str().to_ascii_lowercase();
    let web_body_lower = web.body.to_ascii_lowercase();
    let web_blocked = matches!(web.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
        || web_url_lower.contains("unavailable")
        || web_url_lower.contains("unsupported")
        || web_body_lower.contains("unsupported_location")
        || web_body_lower.contains("not available in your");
    if !web_blocked && !web.status.is_success() {
        return UnlockStatus::Failed(format!("HTTP {}", web.status));
    }

    let api = match fetch(&clients.no_redirect, api_url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let api_body_lower = api.body.to_ascii_lowercase();
    let api_blocked = matches!(api.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
        || api_body_lower.contains("unsupported_location")
        || api_body_lower.contains("not available in your");
    if !api_blocked && api.status.is_server_error() {
        return UnlockStatus::Failed(format!("HTTP {}", api.status));
    }

    // 优先从官网响应取地区，否则通过 Google 域获取 Google 侧识别的出口国家码
    let mut region = extract_google_region(&web.body);
    if region.is_none()
        && let Ok(probe) = fetch(&clients.follow, google_region_url, headers, timeout).await
    {
        region = extract_google_region(&probe.body);
    }

    if web_blocked || api_blocked {
        return UnlockStatus::Unsupported { region };
    }
    if region.as_deref().is_some_and(|r| ANTIGRAVITY_BLOCKED_REGIONS.contains(&r)) {
        return UnlockStatus::Unsupported { region };
    }
    UnlockStatus::Supported { region }
}

async fn check_bahamut(client: &reqwest::Client, device_url: &str, token_url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&REFERER, "https://ani.gamer.com.tw/")];
    let device_reply = match fetch(client, device_url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let device_id = serde_json::from_str::<serde_json::Value>(&device_reply.body)
        .ok()
        .and_then(|v| v.get("deviceid").and_then(serde_json::Value::as_str).map(str::to_owned))
        .filter(|id| !id.is_empty());
    let Some(device_id) = device_id else {
        return if matches!(device_reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS) {
            UnlockStatus::Unsupported { region: None }
        } else {
            UnlockStatus::Failed(format!("HTTP {}", device_reply.status))
        };
    };

    let sep = if token_url.contains('?') { '&' } else { '?' };
    let full_token_url = format!("{token_url}{sep}device={device_id}");
    let token_reply = match fetch(client, &full_token_url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&token_reply.body) else {
        return UnlockStatus::Failed(format!("HTTP {}", token_reply.status));
    };
    if json.get("animeSn").is_some_and(|v| !v.is_null()) {
        UnlockStatus::Supported { region: Some("TW".into()) }
    } else if json.get("error").is_some() {
        UnlockStatus::Unsupported { region: None }
    } else {
        UnlockStatus::Failed("unexpected response".into())
    }
}

/// ChatGPT Web 与 Claude：先从 Cloudflare trace 取地区，再探测主站重定向与风控状态
async fn check_cf_ai(clients: &Clients, trace_url: &str, web_url: &str, timeout: Duration) -> UnlockStatus {
    let region = fetch(&clients.follow, trace_url, &[], timeout).await.ok().and_then(|r| parse_cf_trace_loc(&r.body));

    let reply = match fetch(&clients.no_redirect, web_url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };

    let loc_lower = reply.location.as_deref().unwrap_or_default().to_ascii_lowercase();
    let body_lower = reply.body.to_ascii_lowercase();
    if loc_lower.contains("app-unavailable")
        || loc_lower.contains("unsupported")
        || loc_lower.contains("unavailable")
        || body_lower.contains("unsupported_country")
        || body_lower.contains("not available in your country")
    {
        return UnlockStatus::Unsupported { region };
    }
    if region.as_deref().is_some_and(|r| AI_BLOCKED_REGIONS.contains(&r)) {
        return UnlockStatus::Unsupported { region };
    }
    if is_cf_challenge(&reply) {
        return UnlockStatus::Risky { region };
    }
    if matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS) {
        return UnlockStatus::Unsupported { region };
    }
    if reply.status.is_success() || reply.status.is_redirection() {
        UnlockStatus::Supported { region }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

async fn check_disney_plus(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9")];
    let reply = match fetch(client, url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let final_url = reply.final_url.as_str().to_ascii_lowercase();
    let body_lower = reply.body.to_ascii_lowercase();
    let region = extract_locale_region(reply.final_url.path())
        .or_else(|| extract_json_country(&reply.body, &["countryCode", "country_code"]));

    if final_url.contains("unavailable")
        || final_url.contains("preview.disneyplus.com")
        || body_lower.contains("not available in your region")
        || body_lower.contains("not available in your location")
    {
        return UnlockStatus::Unsupported { region };
    }
    if matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS) {
        return UnlockStatus::Unsupported { region };
    }
    if reply.status.is_success() {
        UnlockStatus::Supported { region }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

async fn check_gemini(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9"), (&COOKIE, "CONSENT=YES+cb; SOCS=CAI")];
    let reply = match fetch(client, url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let region = extract_google_region(&reply.body);
    let final_url = reply.final_url.as_str().to_ascii_lowercase();
    let body_lower = reply.body.to_ascii_lowercase();

    if reply.body.contains("45631641,null,true") {
        return UnlockStatus::Supported { region };
    }
    if reply.body.contains("45631641,null,false")
        || final_url.contains("unsupported")
        || body_lower.contains("not available in your country")
        || body_lower.contains("isn't supported in your country")
    {
        return UnlockStatus::Unsupported { region };
    }
    if matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS) {
        return UnlockStatus::Unsupported { region };
    }
    if reply.status.is_success() && body_lower.contains("gemini") {
        UnlockStatus::Supported { region }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

async fn check_muse_ai(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let reply = match fetch(client, url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let loc_lower = reply.location.as_deref().unwrap_or_default().to_ascii_lowercase();
    let body_lower = reply.body.to_ascii_lowercase();

    if loc_lower.contains("aymh") || body_lower.contains("auth.muse.ai/aymh") || is_cf_challenge(&reply) {
        return UnlockStatus::Risky { region: None };
    }
    if loc_lower.contains("unavailable")
        || loc_lower.contains("not-available")
        || body_lower.contains("not available in your")
        || matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
    {
        return UnlockStatus::Unsupported { region: None };
    }
    if reply.status.is_success() || reply.status.is_redirection() {
        UnlockStatus::Supported { region: None }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

async fn check_netflix(
    client: &reqwest::Client,
    non_original_url: &str,
    original_url: &str,
    timeout: Duration,
) -> UnlockStatus {
    let non_orig = match fetch(client, non_original_url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    if non_orig.status.is_success() || non_orig.status.is_redirection() {
        let region = netflix_region(&non_orig);
        return UnlockStatus::Supported { region };
    }
    if !matches!(non_orig.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        return UnlockStatus::Failed(format!("HTTP {}", non_orig.status));
    }

    let orig = match fetch(client, original_url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    if orig.status.is_success() || orig.status.is_redirection() {
        let region = netflix_region(&orig);
        UnlockStatus::OriginalsOnly { region }
    } else if matches!(orig.status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        UnlockStatus::Unsupported { region: None }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", orig.status))
    }
}

async fn check_prime_video(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9")];
    let reply = match fetch(client, url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let region = extract_json_country(&reply.body, &["currentTerritory"]);
    let body_lower = reply.body.to_ascii_lowercase();
    if body_lower.contains("\"isvpn\":true")
        || body_lower.contains("not available in your location")
        || matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
    {
        return UnlockStatus::Unsupported { region };
    }
    match region {
        Some(ref code) if code == "CN" => UnlockStatus::Unsupported { region },
        Some(_) => UnlockStatus::Supported { region },
        None => UnlockStatus::Unsupported { region: None },
    }
}

async fn check_spotify(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let reply = match fetch(client, url, &[], timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let loc_lower = reply.location.as_deref().unwrap_or_default().to_ascii_lowercase();
    let body_lower = reply.body.to_ascii_lowercase();

    if loc_lower.contains("unavailable")
        || loc_lower.contains("not-available")
        || body_lower.contains("not available in your country")
        || matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
    {
        return UnlockStatus::Unsupported { region: None };
    }
    if reply.status.is_redirection() {
        let region = reply
            .location
            .as_deref()
            .and_then(|loc| Url::parse(loc).ok().map(|u| u.path().to_owned()).or_else(|| Some(loc.to_owned())))
            .and_then(|path| extract_spotify_region(&path));
        return UnlockStatus::Supported { region };
    }
    if reply.status.is_success() {
        let region = extract_json_country(&reply.body, &["market", "country"]);
        UnlockStatus::Supported { region }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

async fn check_tiktok(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9")];
    let reply = match fetch(client, url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let region = extract_json_country(&reply.body, &["region"]);
    let body_lower = reply.body.to_ascii_lowercase();
    if matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
        || body_lower.contains("access denied")
        || body_lower.contains("not available in your")
    {
        return UnlockStatus::Unsupported { region };
    }
    match region {
        Some(ref code) if TIKTOK_BLOCKED_REGIONS.contains(&code.as_str()) => UnlockStatus::Unsupported { region },
        Some(_) => UnlockStatus::Supported { region },
        None => UnlockStatus::Unsupported { region: None },
    }
}

async fn check_youtube_premium(client: &reqwest::Client, url: &str, timeout: Duration) -> UnlockStatus {
    let headers = &[(&ACCEPT_LANGUAGE, "en-US,en;q=0.9"), (&COOKIE, "CONSENT=YES+cb; SOCS=CAI")];
    let reply = match fetch(client, url, headers, timeout).await {
        Ok(r) => r,
        Err(status) => return status,
    };
    let region = extract_json_country(&reply.body, &["GL", "countryCode"]);
    let body_lower = reply.body.to_ascii_lowercase();

    if body_lower.contains("youtube premium is not available in your country")
        || body_lower.contains("is not available in your country")
        || body_lower.contains("country is not supported")
        || matches!(reply.status, StatusCode::FORBIDDEN | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)
    {
        return UnlockStatus::Unsupported { region };
    }
    if region.as_deref().is_some_and(|r| YOUTUBE_BLOCKED_REGIONS.contains(&r)) {
        return UnlockStatus::Unsupported { region };
    }
    if body_lower.contains("paid_memberships")
        || body_lower.contains("ad-free")
        || body_lower.contains("youtube premium")
        || region.is_some()
    {
        UnlockStatus::Supported { region }
    } else {
        UnlockStatus::Failed(format!("HTTP {}", reply.status))
    }
}

// ---------------------------------------------------------------------------
// 响应解析辅助

fn is_cf_challenge(reply: &PageReply) -> bool {
    if reply.cf_mitigated.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("challenge")) {
        return true;
    }
    if reply.status == StatusCode::FORBIDDEN {
        let lower = reply.body.to_ascii_lowercase();
        return lower.contains("just a moment") || lower.contains("challenge-platform");
    }
    false
}

/// 从 Cloudflare `/cdn-cgi/trace` 文本提取 `loc=XX`
fn parse_cf_trace_loc(body: &str) -> Option<String> {
    body.lines()
        .find_map(|line| line.strip_prefix("loc="))
        .map(str::trim)
        .filter(|code| is_country_code(code))
        .map(str::to_ascii_uppercase)
}

/// 从 JSON 字符串字段提取两位国家码，如 `"currentTerritory":"JP"`
fn extract_json_country(body: &str, keys: &[&str]) -> Option<String> {
    for key in keys {
        let needle = format!("\"{key}\"");
        let mut rest = body;
        while let Some(pos) = rest.find(&needle) {
            rest = &rest[pos + needle.len()..];
            let trimmed = rest.trim_start();
            let Some(after_colon) = trimmed.strip_prefix(':') else { continue };
            let after_colon = after_colon.trim_start();
            let Some(after_quote) = after_colon.strip_prefix('"') else { continue };
            let Some(end) = after_quote.find('"') else { continue };
            let candidate = after_quote[..end].trim();
            if is_country_code(candidate) {
                return Some(candidate.to_ascii_uppercase());
            }
        }
    }
    None
}

/// 从形如 `/en-jp/...` 或 `/zh-hk/...` 的语言-地区路径中提取国家码
fn extract_locale_region(path: &str) -> Option<String> {
    let seg = path.trim_start_matches('/').split('/').next()?;
    let (_, country) = seg.split_once('-')?;
    is_country_code(country).then(|| country.to_ascii_uppercase())
}

/// Spotify 跳转路径形如 `/jp-en/`、`/tw-zh/` 或 `/us/`
fn extract_spotify_region(path: &str) -> Option<String> {
    let seg = path.trim_start_matches('/').split('/').next()?;
    let code = seg.split_once('-').map_or(seg, |(cc, _)| cc);
    is_country_code(code).then(|| code.to_ascii_uppercase())
}

/// Netflix 跳转头形如 `https://www.netflix.com/jp/title/70143836` 或 `/tw-en/title/...`；无前缀时为 US
fn netflix_region(reply: &PageReply) -> Option<String> {
    let path = reply
        .location
        .as_deref()
        .and_then(|loc| Url::parse(loc).ok().map(|u| u.path().to_owned()).or_else(|| Some(loc.to_owned())));
    if let Some(path) = path {
        let trimmed = path.trim_start_matches('/');
        if trimmed.starts_with("title/") {
            return Some("US".into());
        }
        if let Some((prefix, _)) = trimmed.split_once("/title/") {
            let code = prefix.split_once('-').map_or(prefix, |(cc, _)| cc);
            if is_country_code(code) {
                return Some(code.to_ascii_uppercase());
            }
        }
    }
    if reply.status == StatusCode::OK { Some("US".into()) } else { None }
}

/// 提取 Google 页面中的地区标记并统一转为两位国家码（优先 `,2,1,200,"XXX"`，其次 JSON `GL` / `countryCode`）
fn extract_google_region(body: &str) -> Option<String> {
    extract_gemini_region(body)
        .or_else(|| extract_json_country(body, &["GL", "countryCode"]))
        .map(|code| normalize_country_code(&code))
}

/// Gemini 页面中的地区标记 `",2,1,200,\"USA\""` 或两位代码
fn extract_gemini_region(body: &str) -> Option<String> {
    let marker = ",2,1,200,\"";
    let pos = body.find(marker)?;
    let rest = &body[pos + marker.len()..];
    let end = rest.find('"')?;
    let code = rest[..end].trim();
    if (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(code.to_ascii_uppercase())
    } else {
        None
    }
}

/// 常见 ISO 3166-1 alpha-3 国家码转为 alpha-2，便于统一展示和黑名单匹配
fn normalize_country_code(code: &str) -> String {
    let upper = code.to_ascii_uppercase();
    match upper.as_str() {
        "AFG" => "AF".into(),
        "ARG" => "AR".into(),
        "AUS" => "AU".into(),
        "AUT" => "AT".into(),
        "BEL" => "BE".into(),
        "BLR" => "BY".into(),
        "BRA" => "BR".into(),
        "CAN" => "CA".into(),
        "CHE" => "CH".into(),
        "CHL" => "CL".into(),
        "CHN" => "CN".into(),
        "CUB" => "CU".into(),
        "DEU" => "DE".into(),
        "DNK" => "DK".into(),
        "ESP" => "ES".into(),
        "FIN" => "FI".into(),
        "FRA" => "FR".into(),
        "GBR" => "GB".into(),
        "HKG" => "HK".into(),
        "IDN" => "ID".into(),
        "IND" => "IN".into(),
        "IRL" => "IE".into(),
        "IRN" => "IR".into(),
        "ISR" => "IL".into(),
        "ITA" => "IT".into(),
        "JPN" => "JP".into(),
        "KOR" => "KR".into(),
        "MAC" => "MO".into(),
        "MEX" => "MX".into(),
        "MYS" => "MY".into(),
        "NLD" => "NL".into(),
        "NOR" => "NO".into(),
        "NZL" => "NZ".into(),
        "PHL" => "PH".into(),
        "POL" => "PL".into(),
        "PRK" => "KP".into(),
        "PRT" => "PT".into(),
        "RUS" => "RU".into(),
        "SAU" => "SA".into(),
        "SGP" => "SG".into(),
        "SWE" => "SE".into(),
        "SYR" => "SY".into(),
        "THA" => "TH".into(),
        "TUR" => "TR".into(),
        "TWN" => "TW".into(),
        "UKR" => "UA".into(),
        "USA" => "US".into(),
        "VEN" => "VE".into(),
        "VNM" => "VN".into(),
        "ZAF" => "ZA".into(),
        _ => upper,
    }
}

fn is_country_code(code: &str) -> bool {
    code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use cm_config::settings::CoreChannel;
    use cm_mihomo::Endpoint;
    use tokio::net::TcpListener;

    use super::*;
    use crate::core::manager::{CoreState, RunMode, ServiceHealth};
    use crate::profiles::download::tests::{response, serve};

    fn proxy_at(addr: std::net::SocketAddr) -> CoreProxy {
        CoreProxy { host: addr.ip(), port: addr.port(), auth: None }
    }

    fn local_endpoints(base: &str) -> Endpoints {
        Endpoints {
            bilibili_mainland: format!("{base}/bili-cn"),
            bilibili_hkmotw: format!("{base}/bili-hk"),
            antigravity_web: format!("{base}/antigravity-web"),
            antigravity_api: format!("{base}/antigravity-api"),
            bahamut_device: format!("{base}/bahamut-device"),
            bahamut_token: format!("{base}/bahamut-token?adID=1"),
            chatgpt_trace: format!("{base}/chatgpt-trace"),
            chatgpt_web: format!("{base}/chatgpt-web"),
            claude_trace: format!("{base}/claude-trace"),
            claude_web: format!("{base}/claude-web"),
            disney_plus: format!("{base}/disney"),
            gemini: format!("{base}/gemini"),
            muse_ai: format!("{base}/muse"),
            netflix_non_original: format!("{base}/netflix-70143836"),
            netflix_original: format!("{base}/netflix-80018499"),
            prime_video: format!("{base}/prime"),
            spotify: format!("{base}/spotify"),
            tiktok: format!("{base}/tiktok"),
            youtube_premium: format!("{base}/yt"),
        }
    }

    #[test]
    fn parses_regions_and_helpers() {
        assert_eq!(parse_cf_trace_loc("fl=1\nloc=JP\ntls=TLSv1.3\n").as_deref(), Some("JP"));
        assert_eq!(parse_cf_trace_loc("loc=invalid\n"), None);
        assert_eq!(extract_json_country(r#"{"currentTerritory":"SG"}"#, &["currentTerritory"]).as_deref(), Some("SG"));
        assert_eq!(extract_json_country(r#"{"GL": "tw"}"#, &["GL"]).as_deref(), Some("TW"));
        assert_eq!(extract_locale_region("/en-jp/home").as_deref(), Some("JP"));
        assert_eq!(extract_spotify_region("/tw-zh/").as_deref(), Some("TW"));
        assert_eq!(extract_spotify_region("/us/").as_deref(), Some("US"));
        assert_eq!(extract_gemini_region(r#"[null,2,1,200,"USA"]"#).as_deref(), Some("USA"));
        assert_eq!(extract_google_region(r#"[null,2,1,200,"USA"]"#).as_deref(), Some("US"));
        assert_eq!(extract_google_region(r#"[null,2,1,200,"HKG"]"#).as_deref(), Some("HK"));
        assert_eq!(extract_google_region(r#"[null,2,1,200,"CHN"]"#).as_deref(), Some("CN"));
    }

    #[tokio::test]
    async fn detects_all_services_through_proxy() {
        let (addr, _) = serve(|head| {
            let path = head.split_whitespace().nth(1).unwrap_or_default();
            if path.ends_with("/bili-cn") {
                response("200 OK", &[], br#"{"code":0}"#)
            } else if path.ends_with("/bili-hk") {
                response("200 OK", &[], br#"{"code":-10403}"#)
            } else if path.ends_with("/antigravity-web") {
                response("200 OK", &[], b"<html>Google Antigravity</html>")
            } else if path.ends_with("/antigravity-api") {
                response("404 Not Found", &[], b"")
            } else if path.ends_with("/bahamut-device") {
                response("200 OK", &[], br#"{"deviceid":"abc123"}"#)
            } else if path.contains("/bahamut-token") && path.contains("device=abc123") {
                response("200 OK", &[], br#"{"animeSn":37783}"#)
            } else if path.ends_with("/chatgpt-trace") {
                response("200 OK", &[], b"loc=US\n")
            } else if path.ends_with("/chatgpt-web") {
                response("200 OK", &[], b"<html>ChatGPT</html>")
            } else if path.ends_with("/claude-trace") {
                response("200 OK", &[], b"loc=HK\n")
            } else if path.ends_with("/claude-web") {
                response("302 Found", &[("location", "https://claude.ai/app-unavailable")], b"")
            } else if path.ends_with("/disney") {
                response("200 OK", &[], br#"{"countryCode":"JP"}"#)
            } else if path.ends_with("/gemini") {
                response("200 OK", &[], br#"[45631641,null,true,2,1,200,"US"]"#)
            } else if path.ends_with("/muse") {
                response("302 Found", &[("location", "https://auth.muse.ai/aymh/?origin=https%3A%2F%2Fmuse.ai")], b"")
            } else if path.ends_with("/netflix-70143836") {
                response("404 Not Found", &[], b"")
            } else if path.ends_with("/netflix-80018499") {
                response("302 Found", &[("location", "https://www.netflix.com/jp/title/80018499")], b"")
            } else if path.ends_with("/prime") {
                response("200 OK", &[], br#"{"currentTerritory":"GB"}"#)
            } else if path.ends_with("/spotify") {
                response("302 Found", &[("location", "https://www.spotify.com/jp-en/")], b"")
            } else if path.ends_with("/tiktok") {
                response("200 OK", &[], br#"{"region":"SG"}"#)
            } else if path.ends_with("/yt") {
                response("200 OK", &[], br#"{"GL":"US"} YouTube Premium ad-free"#)
            } else {
                response("404 Not Found", &[], b"")
            }
        })
        .await;

        let clients = build_clients(&proxy_at(addr)).unwrap();
        let endpoints = local_endpoints("http://unlock.test");
        let timeout = Duration::from_secs(5);

        assert_eq!(
            check_service(&clients, UnlockService::BilibiliMainland, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("CN".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::BilibiliHkMoTw, &endpoints, timeout).await,
            UnlockStatus::Unsupported { region: None }
        );
        assert_eq!(
            check_service(&clients, UnlockService::Antigravity, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("US".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::BahamutAnime, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("TW".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::ChatGptWeb, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("US".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::Claude, &endpoints, timeout).await,
            UnlockStatus::Unsupported { region: Some("HK".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::DisneyPlus, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("JP".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::Gemini, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("US".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::MuseAi, &endpoints, timeout).await,
            UnlockStatus::Risky { region: None }
        );
        assert_eq!(
            check_service(&clients, UnlockService::Netflix, &endpoints, timeout).await,
            UnlockStatus::OriginalsOnly { region: Some("JP".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::PrimeVideo, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("GB".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::Spotify, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("JP".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::TikTok, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("SG".into()) }
        );
        assert_eq!(
            check_service(&clients, UnlockService::YouTubePremium, &endpoints, timeout).await,
            UnlockStatus::Supported { region: Some("US".into()) }
        );
    }

    #[tokio::test]
    async fn antigravity_region_and_block_cases() {
        let (addr, _) = serve(|head| {
            let path = head.split_whitespace().nth(1).unwrap_or_default();
            if path.ends_with("/web-ok") {
                response("200 OK", &[], b"<html>Antigravity</html>")
            } else if path.ends_with("/api-ok") {
                response("404 Not Found", &[], b"")
            } else if path.ends_with("/api-blocked") {
                response("403 Forbidden", &[], br#"{"error":"UNSUPPORTED_LOCATION"}"#)
            } else if path.ends_with("/region-hk") {
                response("200 OK", &[], br#"[null,2,1,200,"HKG"]"#)
            } else if path.ends_with("/region-cn") {
                response("200 OK", &[], br#"[null,2,1,200,"CHN"]"#)
            } else {
                response("404 Not Found", &[], b"")
            }
        })
        .await;

        let clients = build_clients(&proxy_at(addr)).unwrap();
        let timeout = Duration::from_secs(5);
        // 香港支持
        assert_eq!(
            check_antigravity(
                &clients,
                "http://unlock.test/web-ok",
                "http://unlock.test/api-ok",
                "http://unlock.test/region-hk",
                timeout,
            )
            .await,
            UnlockStatus::Supported { region: Some("HK".into()) }
        );
        // 中国大陆不支持
        assert_eq!(
            check_antigravity(
                &clients,
                "http://unlock.test/web-ok",
                "http://unlock.test/api-ok",
                "http://unlock.test/region-cn",
                timeout,
            )
            .await,
            UnlockStatus::Unsupported { region: Some("CN".into()) }
        );
        // API 返回 403 / UNSUPPORTED_LOCATION 时不支持
        assert_eq!(
            check_antigravity(
                &clients,
                "http://unlock.test/web-ok",
                "http://unlock.test/api-blocked",
                "http://unlock.test/region-hk",
                timeout,
            )
            .await,
            UnlockStatus::Unsupported { region: Some("HK".into()) }
        );
    }

    #[tokio::test]
    async fn handles_timeouts_and_core_not_running() {
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = silent.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let clients = build_clients(&proxy_at(addr)).unwrap();
        let endpoints = local_endpoints("http://unlock.test");
        assert_eq!(
            check_service(&clients, UnlockService::MuseAi, &endpoints, Duration::from_millis(200)).await,
            UnlockStatus::Timeout
        );

        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = ConfigStore::<AppSettings>::load(dir.path().join("settings.yaml"));
        let settings = Arc::new(settings);
        let (_, core) = watch::channel(Arc::new(RunState {
            core: CoreState::Stopped,
            service: ServiceHealth::Unknown,
            service_version: None,
            is_elevated: false,
            tun_capable: false,
            controller: Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
            core_version: None,
            core_path: None,
            channel: CoreChannel::Stable,
        }));
        let (_, config) = watch::channel(None);
        let tester = UnlockTester::new(UnlockDeps { core, config, settings: settings.clone() });
        let err = tester.check(UnlockService::Netflix).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::CoreNotRunning);

        // 也验证 Running 但无代理端口时返回 Unsupported
        let (core_tx, core_rx) = watch::channel(Arc::new(RunState {
            core: CoreState::Running {
                mode: RunMode::Sidecar,
                pid: None,
                version: "test".into(),
                since: SystemTime::now(),
            },
            service: ServiceHealth::Unknown,
            service_version: None,
            is_elevated: false,
            tun_capable: false,
            controller: Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
            core_version: None,
            core_path: None,
            channel: CoreChannel::Stable,
        }));
        let _keep = core_tx;
        let (_, config_rx) = watch::channel(Some(Arc::new(RuntimeConfig {
            yaml: "socks-port: 7891\n".into(),
            config: cm_config::yaml::parse_mapping("socks-port: 7891\n").unwrap(),
            exists_keys: Default::default(),
            chain_logs: Default::default(),
            discarded_keys: Vec::new(),
            warnings: Vec::new(),
            dns_override: cm_config::enhance::DnsOverrideState::Disabled,
            profile_uid: None,
            generated_at: SystemTime::now(),
            fingerprint: String::new(),
            tun_forced_off: false,
        })));
        let tester = UnlockTester::new(UnlockDeps { core: core_rx, config: config_rx, settings });
        let err = tester.check(UnlockService::Netflix).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unsupported);
    }
}
