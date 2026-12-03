//! 应用更新检查（docs/07-platform.md §9）：读取发布页上的 `latest.json`，有新版本时提示并给出发布页链接。
//!
//! 只提示，不下载安装包。按安装方式原地更新在 M5，那时清单要先通过 minisign 签名校验；
//! 现在清单里的下载地址一概不用，链接总是指向本项目的发布页。

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use cg_config::settings::UpdateChannel;
use cg_config::{AppSettings, AppState, ConfigStore};
use futures::future::BoxFuture;
use serde::Deserialize;
use tokio::sync::{Mutex, broadcast, watch};

use crate::core::manager::RunState;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::CoreEvent;
use crate::profiles::download::{CoreProxy, Downloader, Request, Strategy};
use crate::profiles::scheduler::PeriodicJob;
use crate::runtime::RuntimeConfig;

pub const RELEASES: &str = "https://github.com/msojocs/clash-master/releases";
/// Alpha 渠道的清单放在这个固定 tag 下，发布稳定版时也更新它
const ALPHA_TAG: &str = "updater-alpha";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_MANIFEST_BYTES: usize = 256 << 10;
/// 更新说明超过这么多字节时截断
const MAX_NOTES_BYTES: usize = 32 << 10;
const TIMEOUT: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// 调度器在内核运行 10 秒后启动，再等 20 秒，合计约 30 秒
const FIRST_CHECK: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUpdate {
    pub channel: UpdateChannel,
    pub current: String,
    pub latest: String,
    /// unix 秒，清单没有写或者格式不对时为 None
    pub pub_date: Option<u64>,
    /// Markdown
    pub notes: String,
    /// 新版本的服务协议版本，清单没有写时为 None
    pub service_protocol: Option<u32>,
    /// 新版本的发布页
    pub page: String,
}

impl AppUpdate {
    /// 比本版本新才算有更新：拒绝降级，也防止重放旧清单。构建元数据不参与比较
    pub fn available(&self) -> bool {
        match (parse_version(&self.current), parse_version(&self.latest)) {
            (Some(current), Some(latest)) => latest.cmp_precedence(&current) == Ordering::Greater,
            _ => false,
        }
    }

    /// 新版本与本版本的服务协议不同：更新后要重新安装服务
    pub fn service_protocol_changed(&self) -> bool {
        self.service_protocol.is_some_and(|p| p != cg_service_ipc::PROTOCOL_VERSION)
    }
}

/// 正在用的是预发布版本
pub fn is_prerelease() -> bool {
    prerelease(CURRENT_VERSION)
}

fn prerelease(version: &str) -> bool {
    parse_version(version).is_some_and(|v| !v.pre.is_empty())
}

/// 实际检查的渠道：正在用预发布版本的，不论设置都检查 Alpha 渠道，否则收不到下一个预发布版本
pub fn effective_channel(setting: UpdateChannel) -> UpdateChannel {
    channel_for(setting, CURRENT_VERSION)
}

fn channel_for(setting: UpdateChannel, current: &str) -> UpdateChannel {
    if prerelease(current) { UpdateChannel::Alpha } else { setting }
}

pub fn manifest_url(releases: &str, channel: UpdateChannel) -> String {
    match channel {
        UpdateChannel::Stable => format!("{releases}/latest/download/latest.json"),
        UpdateChannel::Alpha => format!("{releases}/download/{ALPHA_TAG}/latest.json"),
    }
}

/// 发布页，两个渠道的版本都发布在 `v<version>` tag 下
pub fn release_page(releases: &str, version: &str) -> String {
    format!("{releases}/tag/v{version}")
}

/// latest.json 中用到的字段，其余忽略
#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    pub_date: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    service_protocol: Option<u32>,
}

pub fn parse_manifest(body: &[u8], channel: UpdateChannel, current: &str, releases: &str) -> Result<AppUpdate> {
    let invalid = |what: &str| CoreError::new(ErrorKind::AppUpdate, format!("the update manifest is invalid: {what}"));
    let manifest: Manifest = serde_json::from_slice(body).map_err(|e| invalid(&e.to_string()))?;
    // 版本号会拼进链接，只接受语义化版本
    let latest = parse_version(&manifest.version).ok_or_else(|| invalid("the version is not a semantic version"))?;
    let latest = latest.to_string();
    let pub_date = manifest
        .pub_date
        .as_deref()
        .and_then(|d| d.trim().parse::<jiff::Timestamp>().ok())
        .and_then(|d| u64::try_from(d.as_second()).ok());
    Ok(AppUpdate {
        channel,
        current: current.to_owned(),
        page: release_page(releases, &latest),
        latest,
        pub_date,
        notes: truncate(manifest.notes.as_deref().unwrap_or_default().trim(), MAX_NOTES_BYTES),
        service_protocol: manifest.service_protocol,
    })
}

fn parse_version(v: &str) -> Option<semver::Version> {
    let v = v.trim();
    semver::Version::parse(v.strip_prefix('v').unwrap_or(v)).ok()
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let end = (0..=max).rev().find(|&at| text.is_char_boundary(at)).unwrap_or_default();
    format!("{}\n\n…", &text[..end])
}

pub struct UpdaterDeps {
    pub settings: Arc<ConfigStore<AppSettings>>,
    /// 用户跳过的版本
    pub state: Arc<ConfigStore<AppState>>,
    pub events: broadcast::Sender<CoreEvent>,
    /// 内核在运行时经它的代理端口下载
    pub core: watch::Receiver<Arc<RunState>>,
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
}

pub struct AppUpdater {
    deps: UpdaterDeps,
    releases: String,
    current: String,
    downloader: Downloader,
    /// 定时检查和手动检查不同时进行
    busy: Mutex<()>,
}

impl AppUpdater {
    pub fn new(deps: UpdaterDeps) -> Self {
        Self {
            deps,
            releases: RELEASES.to_owned(),
            current: CURRENT_VERSION.to_owned(),
            downloader: Downloader::new(),
            busy: Mutex::new(()),
        }
    }

    /// 查询所选渠道的最新版本，渠道见 [`effective_channel`]
    pub async fn check(&self) -> Result<AppUpdate> {
        let _busy = self.busy.lock().await;
        let channel = channel_for(self.deps.settings.get().general.update_channel, &self.current);
        let url = manifest_url(&self.releases, channel);
        let body =
            self.downloader.download_bytes(&self.request(&url), MAX_MANIFEST_BYTES, &mut |_, _| {}).await.map_err(
                |e| CoreError::new(ErrorKind::AppUpdate, e.detail).context("downloading the update manifest"),
            )?;
        let update = parse_manifest(&body, channel, &self.current, &self.releases)?;
        tracing::info!(channel = channel.as_str(), current = %update.current, latest = %update.latest, "app update checked");
        Ok(update)
    }

    /// 定时检查：有新版本并且用户没有跳过它时发出 [`CoreEvent::AppUpdateAvailable`]。失败只记日志
    pub async fn check_scheduled(&self) {
        let update = match self.check().await {
            Ok(update) => update,
            Err(e) => {
                tracing::warn!("cannot check for app updates: {e}");
                return;
            }
        };
        if !update.available() {
            return;
        }
        if self.deps.state.get().skipped_version.as_deref() == Some(update.latest.as_str()) {
            tracing::info!(version = %update.latest, "the user skipped this version");
            return;
        }
        let _ = self.deps.events.send(CoreEvent::AppUpdateAvailable(Box::new(update)));
    }

    /// 内核在运行时先走内核代理：一些网络里直连 GitHub 很慢
    fn request<'a>(&self, url: &'a str) -> Request<'a> {
        let core_proxy = self.core_proxy();
        let preferred = if core_proxy.is_some() { Strategy::CoreProxy } else { Strategy::Direct };
        Request { url, user_agent: None, timeout: TIMEOUT, accept_invalid_certs: false, preferred, core_proxy }
    }

    fn core_proxy(&self) -> Option<CoreProxy> {
        if !self.deps.core.borrow().core.is_running() {
            return None;
        }
        CoreProxy::from_config(self.deps.config.borrow().as_deref()?)
    }
}

/// UpdateScheduler 中的定时检查：开启自动检查时启动约 30 秒后一次，之后每 24 小时一次
pub struct UpdateCheckJob(pub Arc<AppUpdater>);

impl PeriodicJob for UpdateCheckJob {
    fn interval(&self, settings: &AppSettings) -> Option<Duration> {
        settings.general.auto_check_update.then_some(CHECK_INTERVAL)
    }

    fn first_delay(&self, _interval: Duration) -> Duration {
        FIRST_CHECK
    }

    fn run(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.0.check_scheduled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::download::tests::{response, serve};
    use crate::runtime::service::tests::{drain, setup};

    fn update(current: &str, latest: &str) -> AppUpdate {
        AppUpdate {
            channel: UpdateChannel::Stable,
            current: current.into(),
            latest: latest.into(),
            pub_date: None,
            notes: String::new(),
            service_protocol: None,
            page: String::new(),
        }
    }

    #[test]
    fn compares_versions() {
        assert!(update("0.1.0", "0.2.0").available());
        assert!(update("0.1.0", "0.1.1").available());
        assert!(!update("0.2.0", "0.2.0").available());
        // 不降级
        assert!(!update("0.2.0", "0.1.9").available());
        // 预发布版本早于正式版
        assert!(update("0.2.0-alpha.1", "0.2.0-alpha.2").available());
        assert!(update("0.2.0-alpha.2", "0.2.0").available());
        assert!(!update("0.2.0", "0.2.0-alpha.3").available());
        assert!(update("0.2.0", "0.3.0-alpha.1").available());
        // 构建元数据不算新版本
        assert!(!update("0.2.0", "0.2.0+build.5").available());
        assert!(!update("0.2.0", "latest").available());
    }

    #[test]
    fn prereleases_check_the_alpha_channel() {
        assert_eq!(channel_for(UpdateChannel::Stable, "0.1.0"), UpdateChannel::Stable);
        assert_eq!(channel_for(UpdateChannel::Alpha, "0.1.0"), UpdateChannel::Alpha);
        assert_eq!(channel_for(UpdateChannel::Stable, "0.1.0+build.5"), UpdateChannel::Stable);
        assert_eq!(channel_for(UpdateChannel::Stable, "0.1.0-beta.1"), UpdateChannel::Alpha);
    }

    #[test]
    fn urls() {
        assert_eq!(manifest_url(RELEASES, UpdateChannel::Stable), format!("{RELEASES}/latest/download/latest.json"));
        assert_eq!(manifest_url("http://h", UpdateChannel::Alpha), "http://h/download/updater-alpha/latest.json");
        assert_eq!(release_page("http://h", "0.3.0-alpha.1"), "http://h/tag/v0.3.0-alpha.1");
    }

    #[test]
    fn parses_manifests() {
        let body = br#"{
            "version": "v0.3.0", "channel": "stable", "pub_date": "2027-03-01T08:00:00Z",
            "notes": "  ## New\n- a\n", "service_protocol": 2,
            "artifacts": { "linux-x86_64-deb": { "url": "https://example.com/x.deb", "sha256": "00", "size": 1 } }
        }"#;
        let update = parse_manifest(body, UpdateChannel::Stable, "0.1.0", "http://h").unwrap();
        assert_eq!(update.latest, "0.3.0");
        assert_eq!(update.current, "0.1.0");
        assert_eq!(update.pub_date, Some(1_803_888_000));
        assert_eq!(update.notes, "## New\n- a");
        assert_eq!(update.service_protocol, Some(2));
        assert!(update.service_protocol_changed());
        // 不用清单里的下载地址
        assert_eq!(update.page, "http://h/tag/v0.3.0");

        let minimal =
            parse_manifest(br#"{"version":"0.3.0","pub_date":"yesterday"}"#, UpdateChannel::Alpha, "0.1.0", "")
                .unwrap();
        assert_eq!((minimal.pub_date, minimal.notes.as_str(), minimal.service_protocol), (None, "", None));
        assert!(!minimal.service_protocol_changed());

        for body in [&br#"{"notes":"x"}"#[..], br#"{"version":"0.3"}"#, br#"{"version":"0.3.0/../x"}"#, b"<html>"] {
            let e = parse_manifest(body, UpdateChannel::Stable, "0.1.0", "").unwrap_err();
            assert_eq!(e.kind, ErrorKind::AppUpdate, "{e}");
        }

        let long = "一".repeat(MAX_NOTES_BYTES);
        let notes = truncate(&long, MAX_NOTES_BYTES);
        assert!(notes.len() <= MAX_NOTES_BYTES + 8 && notes.ends_with('…'));
        assert_eq!(truncate("short", MAX_NOTES_BYTES), "short");
    }

    fn manifest(version: &str) -> Vec<u8> {
        response("200 OK", &[("content-type", "application/json")], format!(r#"{{"version":"{version}"}}"#).as_bytes())
    }

    #[tokio::test]
    async fn checks_and_respects_skipped_versions() {
        let f = setup();
        let latest = Arc::new(parking_lot::Mutex::new("0.3.0".to_owned()));
        let served = latest.clone();
        let (addr, seen) = serve(move |head| {
            if head.starts_with("GET /latest/download/latest.json ") {
                manifest(&served.lock())
            } else if head.starts_with("GET /download/updater-alpha/latest.json ") {
                manifest("0.4.0-alpha.1")
            } else {
                response("404 Not Found", &[], b"")
            }
        })
        .await;
        let state = Arc::new(ConfigStore::<AppState>::load(f.paths.state_file()).0);
        let mut updater = AppUpdater::new(UpdaterDeps {
            settings: f.settings.clone(),
            state: state.clone(),
            events: f.events_tx.clone(),
            core: f.core.subscribe(),
            config: f.service.subscribe(),
        });
        updater.releases = format!("http://{addr}");
        updater.current = "0.2.0".into();
        let mut events = f.events_tx.subscribe();
        let found = |events: &mut broadcast::Receiver<CoreEvent>| -> Vec<String> {
            drain(events)
                .into_iter()
                .filter_map(|e| match e {
                    CoreEvent::AppUpdateAvailable(update) => Some(update.latest),
                    _ => None,
                })
                .collect()
        };

        let update = updater.check().await.unwrap();
        assert_eq!(update.latest, "0.3.0");
        assert!(update.available());
        assert_eq!(update.page, format!("http://{addr}/tag/v0.3.0"));
        // 内核没有运行：直连
        assert!(seen.lock().iter().all(|head| head.starts_with("GET /")));

        updater.check_scheduled().await;
        assert_eq!(found(&mut events), ["0.3.0"]);
        // 跳过之后不再提示这个版本，更新的版本照常提示
        state.update(|s| s.skipped_version = Some("0.3.0".into())).await.unwrap();
        updater.check_scheduled().await;
        assert!(found(&mut events).is_empty());
        *latest.lock() = "0.3.1".into();
        updater.check_scheduled().await;
        assert_eq!(found(&mut events), ["0.3.1"]);
        // 已是最新、清单比当前旧
        for version in ["0.2.0", "0.1.0"] {
            *latest.lock() = version.into();
            updater.check_scheduled().await;
            assert!(found(&mut events).is_empty(), "{version}");
        }

        f.settings.update(|s| s.general.update_channel = UpdateChannel::Alpha).await.unwrap();
        let update = updater.check().await.unwrap();
        assert_eq!((update.channel, update.latest.as_str()), (UpdateChannel::Alpha, "0.4.0-alpha.1"));
        // 预发布版本总是检查 Alpha 渠道
        f.settings.update(|s| s.general.update_channel = UpdateChannel::Stable).await.unwrap();
        updater.current = "0.4.0-alpha.0".into();
        let update = updater.check().await.unwrap();
        assert_eq!((update.channel, update.latest.as_str()), (UpdateChannel::Alpha, "0.4.0-alpha.1"));
        assert!(update.available());

        // 还没有发布过：失败只记日志
        updater.releases = format!("http://{addr}/missing");
        let e = updater.check().await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::AppUpdate);
        assert!(e.detail.contains("404"), "{e}");
        updater.check_scheduled().await;
        assert!(found(&mut events).is_empty());

        let job = UpdateCheckJob(Arc::new(updater));
        let mut settings = AppSettings::default();
        assert_eq!(job.interval(&settings), Some(CHECK_INTERVAL));
        assert_eq!(job.first_delay(CHECK_INTERVAL), FIRST_CHECK);
        settings.general.auto_check_update = false;
        assert_eq!(job.interval(&settings), None);
    }
}
