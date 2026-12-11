//! 应用更新检查与后台下载（docs/07-platform.md §9）：读取发布页上的 `latest.json`，
//! 有新版本时匹配当前平台和安装方式对应的产物，支持在软件内后台流式下载、校验 SHA-256 与取消。

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cm_config::fs::create_private_dir;
use cm_config::settings::UpdateChannel;
use cm_config::{AppSettings, AppState, ConfigStore};
use cm_platform::install::InstallKind;
use futures::future::BoxFuture;
use parking_lot::Mutex as SyncMutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard, broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::core::manager::RunState;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::CoreEvent;
use crate::profiles::download::{
    CoreProxy, Downloader, Request, Strategy, default_github_mirrors, github_mirror_candidates,
};
use crate::profiles::scheduler::PeriodicJob;
use crate::runtime::RuntimeConfig;
use crate::task::cancellable;

pub const RELEASES: &str = "https://github.com/msojocs/clash-maid/releases";
/// Alpha 渠道的清单放在这个固定 tag 下，发布稳定版时也更新它
const ALPHA_TAG: &str = "updater-alpha";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_MANIFEST_BYTES: usize = 256 << 10;
/// 安装包大小上限（512 MiB）
const MAX_PACKAGE_BYTES: u64 = 512 << 20;
/// 更新说明超过这么多字节时截断
const MAX_NOTES_BYTES: usize = 32 << 10;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
/// 下载进度至少间隔这么多字节才通知一次
const PROGRESS_STEP: u64 = 256 << 10;
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// 调度器在内核运行 10 秒后启动，再等 20 秒，合计约 30 秒
const FIRST_CHECK: Duration = Duration::from_secs(20);

/// 当前平台和安装方式对应的安装包产物
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateArtifact {
    /// 清单中的键名，例如 `windows-x86_64-setup`
    pub key: String,
    /// 下载保存的文件名，例如 `clash-maid_0.3.0_x64-setup.exe`
    pub name: String,
    pub url: String,
    /// 小写 64 位十六进制 SHA-256
    pub sha256: String,
    /// 清单声明的字节数，未声明时为 0
    pub size: u64,
}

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
    /// 匹配当前安装方式的可下载安装包；发行版仓库或清单未包含当前平台时为 None
    pub artifact: Option<UpdateArtifact>,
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
        self.service_protocol.is_some_and(|p| p != cm_service_ipc::PROTOCOL_VERSION)
    }
}

/// 应用更新的实时进度
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AppUpdateProgress {
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
        received: u64,
        /// 服务器和清单都未声明长度时为 None
        total: Option<u64>,
    },
    /// 校验已下载文件的 SHA-256 完整性
    Verifying {
        version: String,
    },
}

/// 后台下载完成后的本地安装包信息
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedUpdate {
    pub version: String,
    pub path: PathBuf,
    /// 是否直接复用了已存在且校验通过的本地缓存文件
    pub reused: bool,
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

/// 根据平台、架构、安装方式生成候选的 `artifacts` 键（按优先级排序）。
/// `InstallKind::Distro` 返回空列表：由发行版包管理器管理，不自动下载。
pub fn artifact_keys(os: &str, arch: &str, kind: InstallKind, is_portable: bool) -> Vec<String> {
    let suffix = match kind {
        InstallKind::Nsis => Some("setup"),
        InstallKind::Portable => Some("portable"),
        InstallKind::Deb => Some("deb"),
        InstallKind::Rpm => Some("rpm"),
        InstallKind::Tar => Some("tar"),
        InstallKind::AppImage => Some("appimage"),
        InstallKind::Dmg => Some("dmg"),
        InstallKind::Distro => return Vec::new(),
        InstallKind::Unknown => None,
    };
    if let Some(suffix) = suffix {
        return vec![format!("{os}-{arch}-{suffix}")];
    }
    match os {
        "windows" => {
            if is_portable {
                vec![format!("windows-{arch}-portable"), format!("windows-{arch}-setup")]
            } else {
                vec![format!("windows-{arch}-setup"), format!("windows-{arch}-portable")]
            }
        }
        "linux" => vec![format!("linux-{arch}-appimage"), format!("linux-{arch}-tar")],
        "macos" => vec![format!("macos-{arch}-dmg")],
        _ => Vec::new(),
    }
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
    #[serde(default)]
    artifacts: BTreeMap<String, ManifestArtifact>,
}

#[derive(Deserialize)]
struct ManifestArtifact {
    url: String,
    sha256: String,
    #[serde(default)]
    size: u64,
}

pub fn parse_manifest(body: &[u8], channel: UpdateChannel, current: &str, releases: &str) -> Result<AppUpdate> {
    parse_manifest_for(
        body,
        channel,
        current,
        releases,
        std::env::consts::OS,
        std::env::consts::ARCH,
        InstallKind::Unknown,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn parse_manifest_for(
    body: &[u8],
    channel: UpdateChannel,
    current: &str,
    releases: &str,
    os: &str,
    arch: &str,
    install_kind: InstallKind,
    is_portable: bool,
) -> Result<AppUpdate> {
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
    let artifact = select_artifact(&manifest.artifacts, releases, &latest, os, arch, install_kind, is_portable);
    Ok(AppUpdate {
        channel,
        current: current.to_owned(),
        page: release_page(releases, &latest),
        latest,
        pub_date,
        notes: truncate(manifest.notes.as_deref().unwrap_or_default().trim(), MAX_NOTES_BYTES),
        service_protocol: manifest.service_protocol,
        artifact,
    })
}

fn select_artifact(
    artifacts: &BTreeMap<String, ManifestArtifact>,
    releases: &str,
    version: &str,
    os: &str,
    arch: &str,
    install_kind: InstallKind,
    is_portable: bool,
) -> Option<UpdateArtifact> {
    let expected_prefix = format!("{}/download/v{version}/", releases.trim_end_matches('/'));
    for key in artifact_keys(os, arch, install_kind, is_portable) {
        let Some(entry) = artifacts.get(&key) else { continue };
        // 安全限制：只允许从本项目的当前发布 tag 下载，且文件名不含路径分隔符或穿越片段
        let Some(name) = entry.url.strip_prefix(&expected_prefix) else {
            tracing::warn!(key, url = %entry.url, "ignoring update artifact with unexpected url");
            continue;
        };
        if !is_safe_filename(name) {
            tracing::warn!(key, name, "ignoring update artifact with unsafe filename");
            continue;
        }
        let sha256 = entry.sha256.trim().to_ascii_lowercase();
        if !is_sha256_hex(&sha256) {
            tracing::warn!(key, "ignoring update artifact with invalid sha256");
            continue;
        }
        return Some(UpdateArtifact { key, name: name.to_owned(), url: entry.url.clone(), sha256, size: entry.size });
    }
    None
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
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
    pub updates_dir: PathBuf,
    pub install_kind: InstallKind,
    pub is_portable: bool,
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
    mirrors: Vec<String>,
    preferred_source: SyncMutex<usize>,
    current: String,
    os: String,
    arch: String,
    downloader: Downloader,
    progress: watch::Sender<AppUpdateProgress>,
    /// 检查和下载同一时间只进行一个
    busy: Mutex<()>,
}

impl AppUpdater {
    pub fn new(deps: UpdaterDeps) -> Self {
        Self {
            deps,
            releases: RELEASES.to_owned(),
            mirrors: default_github_mirrors(),
            preferred_source: SyncMutex::new(0),
            current: CURRENT_VERSION.to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            downloader: Downloader::new(),
            progress: watch::Sender::new(AppUpdateProgress::Idle),
            busy: Mutex::new(()),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<AppUpdateProgress> {
        self.progress.subscribe()
    }

    /// 查询所选渠道的最新版本，渠道见 [`effective_channel`]
    pub async fn check(&self) -> Result<AppUpdate> {
        let _busy = self.lock()?;
        let _idle = BackToIdle(&self.progress);
        self.progress.send_replace(AppUpdateProgress::Checking);
        let channel = channel_for(self.deps.settings.get().general.update_channel, &self.current);
        let url = manifest_url(&self.releases, channel);
        let preferred = *self.preferred_source.lock();
        let mut errors = Vec::new();
        for (source_idx, candidate_url) in github_mirror_candidates(&url, &self.mirrors, preferred) {
            let body = match self
                .downloader
                .download_bytes(
                    &self.request(&candidate_url, MANIFEST_TIMEOUT, source_idx > 0),
                    MAX_MANIFEST_BYTES,
                    &mut |_, _| {},
                )
                .await
            {
                Ok(body) => body,
                Err(e) => {
                    tracing::warn!(source = source_idx, "cannot download the update manifest: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };
            match parse_manifest_for(
                &body,
                channel,
                &self.current,
                &self.releases,
                &self.os,
                &self.arch,
                self.deps.install_kind,
                self.deps.is_portable,
            ) {
                Ok(update) => {
                    *self.preferred_source.lock() = source_idx;
                    tracing::info!(
                        channel = channel.as_str(),
                        source = source_idx,
                        current = %update.current,
                        latest = %update.latest,
                        artifact = update.artifact.as_ref().map(|a| a.key.as_str()),
                        "app update checked"
                    );
                    return Ok(update);
                }
                Err(e) => {
                    tracing::warn!(source = source_idx, "invalid update manifest: {e}");
                    errors.push(e.detail);
                }
            }
        }
        Err(CoreError::new(ErrorKind::AppUpdate, errors.join("; ")).context("downloading the update manifest"))
    }

    /// 定时检查：有新版本并且用户没有跳过它时发出 [`CoreEvent::AppUpdateAvailable`]。失败只记日志
    pub async fn check_scheduled(&self) {
        if self.busy.try_lock().is_err() {
            return;
        }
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

    /// 后台流式下载安装包到 `<data>/updates/` 并校验 SHA-256。
    /// 若同一版本的安装包已存在且校验通过，则直接复用；下载和校验期间可随时取消。
    pub async fn download(&self, update: &AppUpdate, token: &CancellationToken) -> Result<DownloadedUpdate> {
        let _busy = self.lock()?;
        let _idle = BackToIdle(&self.progress);
        let artifact = update.artifact.as_ref().ok_or_else(|| {
            CoreError::new(ErrorKind::Unsupported, "no downloadable update package is available for this platform")
        })?;
        let version = update.latest.clone();
        let dir = self.deps.updates_dir.clone();
        tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || create_private_dir(&dir)
        })
        .await?
        .map_err(|e| CoreError::from(e).context("creating the updates directory"))?;

        let dest = dir.join(&artifact.name);
        // 如果目标文件已存在，先校验 SHA-256；通过则直接复用，避免重复下载
        if dest.is_file() {
            self.progress.send_replace(AppUpdateProgress::Verifying { version: version.clone() });
            let check_path = dest.clone();
            let expected_sha = artifact.sha256.clone();
            let expected_size = artifact.size;
            let matched = cancellable(token, async move {
                tokio::task::spawn_blocking(move || verify_existing(&check_path, &expected_sha, expected_size)).await?
            })
            .await;
            if let Ok(true) = matched {
                tracing::info!(%version, path = %dest.display(), "reusing already downloaded update package");
                return Ok(DownloadedUpdate { version, path: dest, reused: true });
            }
            if token.is_cancelled() {
                return Err(CoreError::cancelled());
            }
            let _ = fs::remove_file(&dest);
        }

        let part = dir.join(format!("{}.part", artifact.name));
        let result = self.download_to_part(&version, artifact, &part, token).await;
        match result {
            Ok(()) => {
                let finalize_dir = dir.clone();
                let finalize_part = part.clone();
                let finalize_dest = dest.clone();
                let keep_name = artifact.name.clone();
                let is_appimage = artifact.key.ends_with("-appimage");
                tokio::task::spawn_blocking(move || {
                    finalize_file(&finalize_part, &finalize_dest, is_appimage)?;
                    cleanup_other_files(&finalize_dir, &keep_name);
                    Ok::<_, io::Error>(())
                })
                .await?
                .map_err(|e| CoreError::from(e).context("saving the downloaded update"))?;
                tracing::info!(%version, path = %dest.display(), "app update downloaded and verified");
                Ok(DownloadedUpdate { version, path: dest, reused: false })
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                if !e.is_cancelled() {
                    tracing::warn!(%version, "app update download failed: {e}");
                }
                Err(e)
            }
        }
    }

    async fn download_to_part(
        &self,
        version: &str,
        artifact: &UpdateArtifact,
        part: &Path,
        token: &CancellationToken,
    ) -> Result<()> {
        let declared_total = (artifact.size > 0).then_some(artifact.size);
        let preferred = *self.preferred_source.lock();
        let mut errors = Vec::new();
        for (source_idx, candidate_url) in github_mirror_candidates(&artifact.url, &self.mirrors, preferred) {
            if token.is_cancelled() {
                return Err(CoreError::cancelled());
            }
            self.progress.send_replace(AppUpdateProgress::Downloading {
                version: version.to_owned(),
                received: 0,
                total: declared_total,
            });
            let mut sent = 0;
            let mut on_progress = |received: u64, total: Option<u64>| {
                let total = total.or(declared_total);
                if received == 0 || received >= sent + PROGRESS_STEP || Some(received) == total {
                    sent = received;
                    self.progress.send_replace(AppUpdateProgress::Downloading {
                        version: version.to_owned(),
                        received,
                        total,
                    });
                }
            };
            let req = self.request(&candidate_url, DOWNLOAD_TIMEOUT, source_idx > 0);
            let (written, sha256, _) = match cancellable(
                token,
                self.downloader.download_to_file(&req, part, MAX_PACKAGE_BYTES, &mut on_progress),
            )
            .await
            {
                Ok(ok) => ok,
                Err(e) if e.is_cancelled() => return Err(e),
                Err(e) => {
                    let _ = fs::remove_file(part);
                    tracing::warn!(source = source_idx, package = %artifact.name, "app update download failed: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };

            self.progress.send_replace(AppUpdateProgress::Verifying { version: version.to_owned() });
            if token.is_cancelled() {
                return Err(CoreError::cancelled());
            }
            if artifact.size > 0 && written != artifact.size {
                let _ = fs::remove_file(part);
                let msg =
                    format!("the downloaded file size ({written}) does not match the manifest ({})", artifact.size);
                tracing::warn!(source = source_idx, package = %artifact.name, "{msg}");
                errors.push(msg);
                continue;
            }
            if sha256 != artifact.sha256 {
                let _ = fs::remove_file(part);
                let msg = "the SHA-256 checksum of the downloaded update does not match the manifest";
                tracing::warn!(source = source_idx, package = %artifact.name, "{msg}");
                errors.push(msg.to_owned());
                continue;
            }
            *self.preferred_source.lock() = source_idx;
            return Ok(());
        }
        Err(CoreError::new(ErrorKind::AppUpdate, errors.join("; ")).context(format!("downloading {}", artifact.name)))
    }

    fn lock(&self) -> Result<MutexGuard<'_, ()>> {
        self.busy
            .try_lock()
            .map_err(|_| CoreError::new(ErrorKind::AppUpdate, "another app update task is already in progress"))
    }

    /// 官方源在内核运行时优先走内核代理；镜像源优先直连
    fn request<'a>(&self, url: &'a str, timeout: Duration, is_mirror: bool) -> Request<'a> {
        let core_proxy = self.core_proxy();
        let preferred = if !is_mirror && core_proxy.is_some() { Strategy::CoreProxy } else { Strategy::Direct };
        Request { url, user_agent: None, timeout, accept_invalid_certs: false, preferred, core_proxy }
    }

    fn core_proxy(&self) -> Option<CoreProxy> {
        if !self.deps.core.borrow().core.is_running() {
            return None;
        }
        CoreProxy::from_config(self.deps.config.borrow().as_deref()?)
    }
}

struct BackToIdle<'a>(&'a watch::Sender<AppUpdateProgress>);

impl Drop for BackToIdle<'_> {
    fn drop(&mut self) {
        self.0.send_replace(AppUpdateProgress::Idle);
    }
}

fn verify_existing(path: &Path, expected_sha256: &str, expected_size: u64) -> Result<bool> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let size = io::copy(&mut file, &mut hasher)?;
    if expected_size > 0 && size != expected_size {
        return Ok(false);
    }
    Ok(hex::encode(hasher.finalize()) == expected_sha256)
}

fn finalize_file(part: &Path, dest: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = fs::metadata(part)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(part, perms)?;
    }
    #[cfg(not(unix))]
    let _ = executable;

    // Windows 上 rename 不能直接覆盖已存在文件，先删除旧目标
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(part, dest)
}

fn cleanup_other_files(dir: &Path, keep_name: &str) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy() != keep_name {
            let _ = fs::remove_file(entry.path());
        }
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
            artifact: None,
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
    fn parses_manifests_and_matches_artifacts() {
        let sha = hex::encode(Sha256::digest(b"installer"));
        let body = format!(
            r#"{{
                "version": "v0.3.0", "channel": "stable", "pub_date": "2027-03-01T08:00:00Z",
                "notes": "  ## New\n- a\n", "service_protocol": 2,
                "artifacts": {{
                    "windows-x86_64-setup": {{ "url": "http://h/download/v0.3.0/clash-maid_0.3.0_x64-setup.exe", "sha256": "{sha}", "size": 9 }},
                    "windows-x86_64-portable": {{ "url": "http://h/download/v0.3.0/clash-maid_0.3.0_x64-portable.zip", "sha256": "{sha}", "size": 9 }},
                    "linux-x86_64-deb": {{ "url": "https://evil.example/x.deb", "sha256": "{sha}", "size": 1 }}
                }}
            }}"#
        );
        let update = parse_manifest_for(
            body.as_bytes(),
            UpdateChannel::Stable,
            "0.1.0",
            "http://h",
            "windows",
            "x86_64",
            InstallKind::Nsis,
            false,
        )
        .unwrap();
        assert_eq!(update.latest, "0.3.0");
        assert_eq!(update.current, "0.1.0");
        assert_eq!(update.pub_date, Some(1_803_888_000));
        assert_eq!(update.notes, "## New\n- a");
        assert_eq!(update.service_protocol, Some(2));
        assert!(update.service_protocol_changed());
        assert_eq!(update.page, "http://h/tag/v0.3.0");
        let artifact = update.artifact.as_ref().unwrap();
        assert_eq!(artifact.key, "windows-x86_64-setup");
        assert_eq!(artifact.name, "clash-maid_0.3.0_x64-setup.exe");
        assert_eq!(artifact.sha256, sha);
        assert_eq!(artifact.size, 9);

        // 便携模式下的 Unknown 优先匹配 portable
        let portable = parse_manifest_for(
            body.as_bytes(),
            UpdateChannel::Stable,
            "0.1.0",
            "http://h",
            "windows",
            "x86_64",
            InstallKind::Unknown,
            true,
        )
        .unwrap();
        assert_eq!(portable.artifact.as_ref().unwrap().key, "windows-x86_64-portable");

        // 发行版包管理器不自动匹配产物
        let distro = parse_manifest_for(
            body.as_bytes(),
            UpdateChannel::Stable,
            "0.1.0",
            "http://h",
            "linux",
            "x86_64",
            InstallKind::Distro,
            false,
        )
        .unwrap();
        assert!(distro.artifact.is_none());

        // 非本项目发布地址的 artifact 被拒绝
        let evil = parse_manifest_for(
            body.as_bytes(),
            UpdateChannel::Stable,
            "0.1.0",
            "http://h",
            "linux",
            "x86_64",
            InstallKind::Deb,
            false,
        )
        .unwrap();
        assert!(evil.artifact.is_none());

        let minimal =
            parse_manifest(br#"{"version":"0.3.0","pub_date":"yesterday"}"#, UpdateChannel::Alpha, "0.1.0", "")
                .unwrap();
        assert_eq!((minimal.pub_date, minimal.notes.as_str(), minimal.service_protocol), (None, "", None));
        assert!(!minimal.service_protocol_changed());
        assert!(minimal.artifact.is_none());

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
            updates_dir: f.paths.updates_dir(),
            install_kind: InstallKind::Nsis,
            is_portable: false,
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

    #[tokio::test]
    async fn downloads_verifies_and_reuses_cached_package() {
        let f = setup();
        let payload = b"fake-installer-binary-payload-v0.3.0".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let served_payload = payload.clone();
        let (addr, seen) = serve(move |head| {
            if head.starts_with("GET /download/v0.3.0/clash-maid_0.3.0_x64-setup.exe ") {
                response("200 OK", &[("content-type", "application/octet-stream")], &served_payload)
            } else {
                response("404 Not Found", &[], b"")
            }
        })
        .await;
        let state = Arc::new(ConfigStore::<AppState>::load(f.paths.state_file()).0);
        let mut updater = AppUpdater::new(UpdaterDeps {
            updates_dir: f.paths.updates_dir(),
            install_kind: InstallKind::Nsis,
            is_portable: false,
            settings: f.settings.clone(),
            state,
            events: f.events_tx.clone(),
            core: f.core.subscribe(),
            config: f.service.subscribe(),
        });
        updater.releases = format!("http://{addr}");
        updater.current = "0.2.0".into();
        updater.os = "windows".into();
        updater.arch = "x86_64".into();

        // 预先放一个旧版本文件，下载成功后应被清理
        fs::create_dir_all(f.paths.updates_dir()).unwrap();
        let stale = f.paths.updates_dir().join("clash-maid_0.2.0_x64-setup.exe");
        fs::write(&stale, b"old").unwrap();

        let update = AppUpdate {
            channel: UpdateChannel::Stable,
            current: "0.2.0".into(),
            latest: "0.3.0".into(),
            pub_date: None,
            notes: String::new(),
            service_protocol: None,
            page: format!("http://{addr}/tag/v0.3.0"),
            artifact: Some(UpdateArtifact {
                key: "windows-x86_64-setup".into(),
                name: "clash-maid_0.3.0_x64-setup.exe".into(),
                url: format!("http://{addr}/download/v0.3.0/clash-maid_0.3.0_x64-setup.exe"),
                sha256: sha.clone(),
                size: payload.len() as u64,
            }),
        };

        let token = CancellationToken::new();
        let done = updater.download(&update, &token).await.unwrap();
        assert!(!done.reused);
        assert_eq!(done.version, "0.3.0");
        assert_eq!(fs::read(&done.path).unwrap(), payload);
        assert!(!stale.exists());
        assert_eq!(*updater.subscribe().borrow(), AppUpdateProgress::Idle);
        let requests_after_first = seen.lock().len();
        assert_eq!(requests_after_first, 1);

        // 再次下载同一版本：直接复用，不再发起 HTTP 请求
        let reused = updater.download(&update, &token).await.unwrap();
        assert!(reused.reused);
        assert_eq!(reused.path, done.path);
        assert_eq!(seen.lock().len(), requests_after_first);

        // 校验失败时报错并清理 .part
        fs::remove_file(&done.path).unwrap();
        let mut bad = update.clone();
        bad.artifact.as_mut().unwrap().sha256 = "0".repeat(64);
        let err = updater.download(&bad, &token).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::AppUpdate);
        assert!(!f.paths.updates_dir().join("clash-maid_0.3.0_x64-setup.exe.part").exists());
        assert!(!done.path.exists());

        // 取消时返回 Cancelled
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = updater.download(&update, &cancelled).await.unwrap_err();
        assert!(err.is_cancelled());
    }

    #[tokio::test]
    async fn falls_back_to_mirrors_for_manifest_and_package() {
        let f = setup();
        let payload = b"good-installer-from-second-mirror".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));

        // 官方源总是返回 502
        let (primary, primary_seen) = serve(|_| response("502 Bad Gateway", &[], b"")).await;
        let manifest = format!(
            r#"{{"version":"0.5.0","artifacts":{{"windows-x86_64-setup":{{"url":"http://{primary}/download/v0.5.0/clash-maid_0.5.0_x64-setup.exe","sha256":"{sha}","size":{}}}}}}}"#,
            payload.len()
        );
        // 镜像 1：清单返回 HTML 错页、安装包返回损坏内容
        let (bad_mirror, _) = serve(|head| {
            if head.contains("latest.json") {
                response("200 OK", &[], b"<html>rate limited</html>")
            } else {
                response("200 OK", &[], b"corrupted-bytes-with-wrong-sha256")
            }
        })
        .await;
        // 镜像 2：清单和安装包均正常
        let m_body = manifest.clone();
        let p_body = payload.clone();
        let (good_mirror, good_seen) = serve(move |head| {
            if head.contains(&format!("/http://{primary}/latest/download/latest.json ")) {
                response("200 OK", &[], m_body.as_bytes())
            } else if head.contains(&format!("/http://{primary}/download/v0.5.0/clash-maid_0.5.0_x64-setup.exe ")) {
                response("200 OK", &[], &p_body)
            } else {
                response("404 Not Found", &[], b"")
            }
        })
        .await;

        let state = Arc::new(ConfigStore::<AppState>::load(f.paths.state_file()).0);
        let mut updater = AppUpdater::new(UpdaterDeps {
            updates_dir: f.paths.updates_dir(),
            install_kind: InstallKind::Nsis,
            is_portable: false,
            settings: f.settings.clone(),
            state,
            events: f.events_tx.clone(),
            core: f.core.subscribe(),
            config: f.service.subscribe(),
        });
        updater.releases = format!("http://{primary}");
        updater.mirrors = vec![format!("http://{bad_mirror}"), format!("http://{good_mirror}")];
        updater.current = "0.2.0".into();
        updater.os = "windows".into();
        updater.arch = "x86_64".into();

        // check() 自动回退到镜像 2，并记住镜像 2
        let update = updater.check().await.unwrap();
        assert_eq!(update.latest, "0.5.0");
        assert!(update.artifact.is_some());
        let primary_hits_after_check = primary_seen.lock().len();
        assert!(primary_hits_after_check >= 1);

        // download() 直接优先使用记住的镜像 2，不再请求官方源
        let done = updater.download(&update, &CancellationToken::new()).await.unwrap();
        assert_eq!(fs::read(&done.path).unwrap(), payload);
        assert_eq!(primary_seen.lock().len(), primary_hits_after_check);
        assert!(good_seen.lock().len() >= 2);
    }
}
