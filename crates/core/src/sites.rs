//! “测试”页的网站测试（docs/06-ui.md §4）：经内核的代理端口请求网站，记下收到响应头用的时间。
//! 主页的 IP 信息也经同一个客户端查询（[`crate::ipinfo`]）。
//!
//! 每次都新建连接，不跟随跳转。除了网关错误（内核连不上目标时对 http:// 地址返回 502），
//! 任何 HTTP 状态都算连通。

use std::sync::Arc;
use std::time::{Duration, Instant};

use cg_config::{AppSettings, ConfigStore};
use parking_lot::Mutex;
use reqwest::StatusCode;
use tokio::sync::watch;

use crate::core::manager::RunState;
use crate::error::{CoreError, ErrorKind, Result};
use crate::ipinfo::{self, IpInfo};
use crate::profiles::download::{CoreProxy, describe};
use crate::proxies::DelayState;
use crate::runtime::RuntimeConfig;

pub struct SiteDeps {
    pub core: watch::Receiver<Arc<RunState>>,
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    pub settings: Arc<ConfigStore<AppSettings>>,
}

#[derive(Clone)]
pub struct SiteTester {
    inner: Arc<Inner>,
}

struct Inner {
    deps: SiteDeps,
    /// 代理地址不变时复用客户端
    client: Mutex<Option<(CoreProxy, reqwest::Client)>>,
}

impl SiteTester {
    pub fn new(deps: SiteDeps) -> Self {
        Self { inner: Arc::new(Inner { deps, client: Mutex::new(None) }) }
    }

    /// 超时使用延迟测试的设置。内核没有运行时返回 `CoreNotRunning`。
    pub async fn test(&self, url: &str) -> Result<DelayState> {
        let client = self.client()?;
        let timeout = Duration::from_millis(self.inner.deps.settings.get().latency.timeout_ms.max(1).into());
        Ok(probe(&client, url, timeout).await)
    }

    /// 查询出口 IP 和它的位置。内核没有运行时返回 `CoreNotRunning`。
    pub async fn ip_info(&self) -> Result<IpInfo> {
        let client = self.client()?;
        ipinfo::lookup(&client, ipinfo::SERVICES).await
    }

    fn client(&self) -> Result<reqwest::Client> {
        let deps = &self.inner.deps;
        if !deps.core.borrow().core.is_running() {
            return Err(CoreError::new(ErrorKind::CoreNotRunning, "the core is not running"));
        }
        let config = deps.config.borrow().clone();
        let Some(proxy) = config.as_deref().and_then(CoreProxy::from_config) else {
            return Err(CoreError::new(ErrorKind::Unsupported, "the mixed and HTTP ports are both disabled"));
        };
        let mut cached = self.inner.client.lock();
        if let Some((p, client)) = &*cached
            && *p == proxy
        {
            return Ok(client.clone());
        }
        let client = client(&proxy)?;
        *cached = Some((proxy, client.clone()));
        Ok(client)
    }
}

pub(crate) fn client(proxy: &CoreProxy) -> Result<reqwest::Client> {
    crate::ensure_crypto_provider();
    let mut p = reqwest::Proxy::all(proxy.url())
        .map_err(|e| CoreError::internal(format!("invalid core proxy address: {e}")))?;
    if let Some((user, pass)) = &proxy.auth {
        p = p.basic_auth(user, pass);
    }
    reqwest::Client::builder()
        .no_proxy()
        .proxy(p)
        .redirect(reqwest::redirect::Policy::none())
        // 不复用连接，每次都包括建立连接的时间
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| CoreError::internal(format!("cannot create the HTTP client: {}", describe(e))))
}

async fn probe(client: &reqwest::Client, url: &str, timeout: Duration) -> DelayState {
    let url = match reqwest::Url::parse(url.trim()) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url,
        _ => return DelayState::Failed("not an http(s) URL".into()),
    };
    let started = Instant::now();
    match client.get(url).timeout(timeout).send().await {
        Ok(response) => match response.status() {
            status @ (StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT) => {
                DelayState::Failed(format!("HTTP {status}"))
            }
            _ => DelayState::Ms(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX).max(1)),
        },
        Err(e) if e.is_timeout() => DelayState::Timeout,
        Err(e) => DelayState::Failed(describe(e)),
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::SystemTime;

    use cg_config::settings::CoreChannel;
    use cg_mihomo::Endpoint;
    use tokio::net::TcpListener;

    use super::*;
    use crate::core::manager::{CoreState, RunMode, ServiceHealth};
    use crate::profiles::download::tests::{response, serve};

    fn proxy_at(addr: std::net::SocketAddr) -> CoreProxy {
        CoreProxy { host: addr.ip(), port: addr.port(), auth: None }
    }

    #[tokio::test]
    async fn goes_through_the_proxy_without_following_redirects() {
        let (addr, seen) =
            serve(|_| response("301 Moved Permanently", &[("location", "http://other.test/")], b"")).await;
        let client = client(&proxy_at(addr)).unwrap();
        let result = probe(&client, " http://site.test/ ", Duration::from_secs(5)).await;
        assert!(matches!(result, DelayState::Ms(ms) if ms >= 1), "{result:?}");
        let seen = seen.lock();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("GET http://site.test/ HTTP/1.1\r\n"), "{}", seen[0]);
    }

    #[tokio::test]
    async fn gateway_errors_fail_and_other_statuses_pass() {
        let (addr, _) = serve(|head| {
            if head.starts_with("GET http://down.test/") {
                response("502 Bad Gateway", &[], b"")
            } else {
                response("403 Forbidden", &[], b"")
            }
        })
        .await;
        let client = client(&proxy_at(addr)).unwrap();
        let result = probe(&client, "http://down.test/", Duration::from_secs(5)).await;
        assert!(matches!(&result, DelayState::Failed(m) if m.contains("502")), "{result:?}");
        let result = probe(&client, "http://up.test/", Duration::from_secs(5)).await;
        assert!(matches!(result, DelayState::Ms(_)), "{result:?}");
    }

    #[tokio::test]
    async fn timeouts_and_connection_errors() {
        // 只接受连接，从不应答
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = silent.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let client = client(&proxy_at(addr)).unwrap();
        let result = probe(&client, "http://site.test/", Duration::from_millis(200)).await;
        assert_eq!(result, DelayState::Timeout);

        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap().local_addr().unwrap();
        let client = super::client(&proxy_at(closed)).unwrap();
        let result = probe(&client, "http://site.test/", Duration::from_secs(5)).await;
        assert!(matches!(result, DelayState::Failed(_)), "{result:?}");

        for url in ["ftp://site.test/", "site.test", ""] {
            let result = probe(&client, url, Duration::from_secs(5)).await;
            assert!(matches!(result, DelayState::Failed(_)), "{url}: {result:?}");
        }
    }

    #[tokio::test]
    async fn needs_a_running_core_with_a_proxy_port() {
        let (addr, seen) = serve(|_| response("204 No Content", &[], b"")).await;
        let state = |core| {
            Arc::new(RunState {
                core,
                service: ServiceHealth::Unknown,
                service_version: None,
                is_elevated: false,
                tun_capable: false,
                controller: Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
                core_version: None,
                core_path: None,
                channel: CoreChannel::Stable,
            })
        };
        let config = |text: &str| {
            Some(Arc::new(RuntimeConfig {
                yaml: text.into(),
                config: cg_config::yaml::parse_mapping(text).unwrap(),
                exists_keys: Default::default(),
                chain_logs: Default::default(),
                discarded_keys: Vec::new(),
                warnings: Vec::new(),
                dns_override: cg_config::enhance::DnsOverrideState::Disabled,
                profile_uid: None,
                generated_at: SystemTime::now(),
                fingerprint: String::new(),
                tun_forced_off: false,
            }))
        };
        let dir = tempfile::tempdir().unwrap();
        let (settings, _) = ConfigStore::<AppSettings>::load(dir.path().join("settings.yaml"));
        let (core_tx, core) = watch::channel(state(CoreState::Stopped));
        let (config_tx, config_rx) = watch::channel(config(&format!("mixed-port: {}\n", addr.port())));
        let tester = SiteTester::new(SiteDeps { core, config: config_rx, settings: Arc::new(settings) });

        let e = tester.test("http://site.test/").await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::CoreNotRunning);

        core_tx.send_replace(state(CoreState::Running {
            mode: RunMode::Sidecar,
            pid: None,
            version: "test".into(),
            since: SystemTime::now(),
        }));
        assert!(matches!(tester.test("http://site.test/").await.unwrap(), DelayState::Ms(_)));
        assert_eq!(seen.lock().len(), 1);

        config_tx.send_replace(config("socks-port: 7891\n"));
        let e = tester.test("http://site.test/").await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
    }
}
