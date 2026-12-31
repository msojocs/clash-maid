//! 内核在线升级（docs/02-core.md §10）：拉取 version.txt，下载本机对应的发行包，
//! 解压到暂存目录并用 `-v` 校验版本，再替换用户副本、重启内核；新内核启动失败时换回旧副本。
//! 服务也在用这个通道时，经管理员授权把新内核交给服务（`core install`）。
//!
//! 不使用 mihomo 的 `/upgrade` 接口。

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cm_config::fs::with_suffix;
use cm_config::settings::CoreChannel;
use cm_config::{AppSettings, ConfigStore};
use flate2::read::{DeflateDecoder, GzDecoder};
use parking_lot::Mutex as SyncMutex;
use tokio::sync::{Mutex, MutexGuard, watch};
use tokio_util::sync::CancellationToken;

use super::locator::{CoreLocator, EXE_SUFFIX, query_version, semver};
use super::manager::{CoreManager, CoreState, ServiceHealth, wants_tun};
use super::service::ServiceClient;
use super::service_admin::{Ran, ServiceAdmin};
use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::download::{
    CoreProxy, Downloader, Request, Strategy, default_github_mirrors, github_mirror_candidates,
};
use crate::runtime::RuntimeConfig;
use crate::task::cancellable;
use crate::zip::{CENTRAL_HEADER, EOCD, LOCAL_HEADER};

pub const RELEASES: &str = "https://github.com/MetaCubeX/mihomo/releases";
const ALPHA_TAG: &str = "Prerelease-Alpha";
const MAX_VERSION_BYTES: usize = 1 << 10;
/// 发行包目前约 22 MiB
const MAX_PACKAGE_BYTES: usize = 128 << 20;
/// 解压后约 60 MiB
const MAX_BINARY_BYTES: u64 = 256 << 20;
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
const PACKAGE_TIMEOUT: Duration = Duration::from_secs(600);
/// 下载进度至少间隔这么多字节才通知一次
const PROGRESS_STEP: u64 = 256 << 10;
/// `<data>/cores/.staging/`，与用户副本在同一个文件系统上，改名是原子的
const STAGING: &str = ".staging";
/// Windows 上杀软/Defender 扫描刚写入并执行过 `-v` 的内核时会短暂占用文件，累计退避约 4.75 秒
#[cfg(windows)]
const BUSY_RETRY_DELAYS_MS: &[u64] = &[50, 100, 200, 400, 500, 500, 500, 500, 500, 500, 500, 500];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreUpdate {
    pub channel: CoreChannel,
    /// 当前可用的内核版本，找不到内核时为 None
    pub current: Option<String>,
    pub latest: String,
}

impl CoreUpdate {
    /// 稳定版比较版本号；Alpha 版的版本是提交哈希，不同就算有更新
    pub fn available(&self) -> bool {
        let Some(current) = &self.current else { return true };
        match (semver(current), semver(&self.latest)) {
            (Some(current), Some(latest)) => latest > current,
            _ => *current != self.latest,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpgradeProgress {
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
        received: u64,
        /// 服务器没有声明长度时为 None
        total: Option<u64>,
    },
    /// 解压、校验、替换，然后重启内核
    Installing {
        version: String,
    },
    /// 等管理员授权把新内核交给服务
    Authorizing {
        version: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Upgraded {
    /// 新内核已经在用，或者下次启动内核时使用
    Done,
    /// 没有认证代理，新内核还没有交给服务：用户在终端里运行这条命令，再重启内核
    Manual { command: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageFormat {
    /// Linux：gzip 压缩的单个文件
    Gz,
    /// Windows：只含一个 .exe 的 zip
    Zip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub url: String,
    pub format: PackageFormat,
}

pub fn version_url(releases: &str, channel: CoreChannel) -> String {
    match channel {
        CoreChannel::Stable => format!("{releases}/latest/download/version.txt"),
        CoreChannel::Alpha => format!("{releases}/download/{ALPHA_TAG}/version.txt"),
    }
}

/// 按 docs/02-core.md §1.2 选择发行包：`mihomo-{os}-{arch}[-{variant}]-{version}.{ext}`。
/// `amd64_variant` 只用于 x86-64，例如 `v3`、`compatible`
pub fn package(
    releases: &str,
    channel: CoreChannel,
    version: &str,
    os: &str,
    arch: &str,
    amd64_variant: &str,
) -> Result<Package> {
    let (asset_os, format, ext) = match os {
        "linux" => ("linux", PackageFormat::Gz, "gz"),
        "macos" => ("darwin", PackageFormat::Gz, "gz"),
        "windows" => ("windows", PackageFormat::Zip, "zip"),
        _ => return Err(CoreError::new(ErrorKind::Unsupported, format!("mihomo has no build for {os}"))),
    };
    let arch = match arch {
        "x86_64" => format!("amd64-{amd64_variant}"),
        "aarch64" => "arm64".to_owned(),
        _ => return Err(CoreError::new(ErrorKind::Unsupported, format!("mihomo has no build for {os} {arch}"))),
    };
    let name = format!("mihomo-{asset_os}-{arch}-{version}.{ext}");
    let tag = match channel {
        CoreChannel::Stable => version,
        CoreChannel::Alpha => ALPHA_TAG,
    };
    Ok(Package { url: format!("{releases}/download/{tag}/{name}"), name, format })
}

/// version.txt 的内容，例如 `v1.19.34`、`alpha-faf5a5e`。会拼进 URL，只接受简单的字符
pub fn release_version(text: &str) -> Option<String> {
    let version = text.trim();
    is_token(version).then(|| version.to_owned())
}

fn is_token(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// CPU 支持的最高 x86-64 微架构级别，对应 mihomo 的 `amd64-v1/v2/v3` 构建
#[cfg(target_arch = "x86_64")]
pub fn amd64_level() -> &'static str {
    use std::arch::is_x86_feature_detected as has;

    let v2 = has!("cmpxchg16b") && has!("popcnt") && has!("sse3") && has!("ssse3") && has!("sse4.1") && has!("sse4.2");
    let v3 = v2
        && has!("avx")
        && has!("avx2")
        && has!("bmi1")
        && has!("bmi2")
        && has!("f16c")
        && has!("fma")
        && has!("lzcnt")
        && has!("movbe");
    if v3 {
        "v3"
    } else if v2 {
        "v2"
    } else {
        "v1"
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn amd64_level() -> &'static str {
    "v1"
}

pub struct UpgraderDeps {
    pub cores_dir: PathBuf,
    pub locator: Arc<CoreLocator>,
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub core: CoreManager,
    /// 内核在运行时经它的代理端口下载
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
    /// 特权服务；服务也在用这个通道时，新内核要交给它
    pub service: Option<ServiceClient>,
    /// 这个构建没有服务程序时为 None
    pub service_admin: Option<ServiceAdmin>,
}

pub struct CoreUpgrader {
    deps: UpgraderDeps,
    releases: String,
    mirrors: Vec<String>,
    preferred_source: SyncMutex<usize>,
    downloader: Downloader,
    progress: watch::Sender<UpgradeProgress>,
    /// 检查和安装同一时间只进行一个
    busy: Mutex<()>,
}

impl CoreUpgrader {
    pub fn new(deps: UpgraderDeps) -> Self {
        Self {
            deps,
            releases: RELEASES.to_owned(),
            mirrors: default_github_mirrors(),
            preferred_source: SyncMutex::new(0),
            downloader: Downloader::new(),
            progress: watch::Sender::new(UpgradeProgress::Idle),
            busy: Mutex::new(()),
        }
    }

    /// 测试用：从别的地址下载
    #[doc(hidden)]
    pub fn with_releases(mut self, releases: impl Into<String>) -> Self {
        self.releases = releases.into();
        self
    }

    /// 测试用：指定镜像前缀列表
    #[doc(hidden)]
    pub fn with_mirrors(mut self, mirrors: impl IntoIterator<Item = String>) -> Self {
        self.mirrors = mirrors.into_iter().collect();
        self
    }

    pub fn subscribe(&self) -> watch::Receiver<UpgradeProgress> {
        self.progress.subscribe()
    }

    /// 检查本地是否已有指定渠道的可用内核（用户副本或内置副本）
    pub async fn has_core(&self, channel: CoreChannel) -> bool {
        self.deps.locator.resolve(channel).await.is_ok()
    }

    /// 查询设置中所选渠道的最新版本
    pub async fn check(&self) -> Result<CoreUpdate> {
        let channel = self.deps.settings.get().core.channel;
        self.check_channel(channel).await
    }

    /// 查询指定渠道的最新版本
    pub async fn check_channel(&self, channel: CoreChannel) -> Result<CoreUpdate> {
        let _busy = self.lock()?;
        let _idle = BackToIdle(&self.progress);
        self.progress.send_replace(UpgradeProgress::Checking);
        let url = version_url(&self.releases, channel);
        let preferred = *self.preferred_source.lock();
        let mut errors = Vec::new();
        for (source_idx, candidate_url) in github_mirror_candidates(&url, &self.mirrors, preferred) {
            let body = match self
                .downloader
                .download_bytes(
                    &self.request(&candidate_url, VERSION_TIMEOUT, source_idx > 0),
                    MAX_VERSION_BYTES,
                    &mut |_, _| {},
                )
                .await
            {
                Ok(body) => body,
                Err(e) => {
                    tracing::warn!(source = source_idx, "cannot check the latest core version: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };
            let Some(latest) = std::str::from_utf8(&body).ok().and_then(release_version) else {
                let msg = "unexpected content in version.txt: not a version number";
                tracing::warn!(source = source_idx, "{msg}");
                errors.push(msg.to_owned());
                continue;
            };
            *self.preferred_source.lock() = source_idx;
            let current = self.current_version(channel).await;
            tracing::info!(
                channel = channel.as_str(),
                source = source_idx,
                current = current.as_deref(),
                %latest,
                "core update checked"
            );
            return Ok(CoreUpdate { channel, current, latest });
        }
        Err(failed(CoreError::new(ErrorKind::CoreUpgrade, errors.join("; ")), "checking the latest version"))
    }

    /// 当前生效的内核版本：按设置走服务模式且服务就绪时优先看服务登记的版本，否则看本地内核，
    /// 任一方缺失时回退到另一方
    pub(crate) async fn current_version(&self, channel: CoreChannel) -> Option<String> {
        let service_ready = self.deps.core.state().service == ServiceHealth::Ready;
        let prefer_service = service_ready && self.prefers_service();
        if prefer_service && let Some(version) = self.service_version(channel).await {
            return Some(version);
        }
        if let Ok(binary) = self.deps.locator.resolve(channel).await {
            return Some(binary.version);
        }
        if service_ready && !prefer_service {
            return self.service_version(channel).await;
        }
        None
    }

    async fn service_version(&self, channel: CoreChannel) -> Option<String> {
        let service = self.deps.service.as_ref()?;
        let cores = service
            .cores()
            .await
            .map_err(|e| tracing::warn!("cannot list the cores of the system service: {e}"))
            .ok()?;
        cores.into_iter().find(|(c, _)| *c == channel).map(|(_, version)| version)
    }

    /// 下载并替换 `update.channel` 的用户副本，服务也在用时交给服务，这个渠道正在使用时重启内核。
    /// 下载和校验期间可以取消；替换之后不再响应取消。用户拒绝授权时返回 [`ErrorKind::Cancelled`]，
    /// 用户副本换回旧的
    pub async fn install(&self, update: &CoreUpdate, token: &CancellationToken) -> Result<Upgraded> {
        let _busy = self.lock()?;
        let _idle = BackToIdle(&self.progress);
        let staging = self.deps.cores_dir.join(STAGING);
        let result = self.install_locked(update, token, &staging).await;
        let cleanup = tokio::task::spawn_blocking(move || remove_dir(&staging)).await;
        if let Ok(Err(e)) = cleanup {
            tracing::warn!("cannot remove the staging directory: {e}");
        }
        if let Err(e) = &result
            && !e.is_cancelled()
        {
            tracing::warn!(version = %update.latest, "core upgrade failed: {e}");
        }
        result
    }

    async fn install_locked(&self, update: &CoreUpdate, token: &CancellationToken, staging: &Path) -> Result<Upgraded> {
        let version = &update.latest;
        let variant = self.amd64_variant();
        let package =
            package(&self.releases, update.channel, version, std::env::consts::OS, std::env::consts::ARCH, &variant)?;
        tracing::info!(%version, package = %package.name, "upgrading the core");

        let staged = self.download_and_stage(&package, version, staging, token).await?;
        if token.is_cancelled() {
            return Err(CoreError::cancelled());
        }

        // Linux 和 Windows 都允许给运行中的可执行文件改名，替换时不用先停止内核
        let target = self.deps.locator.user_path(update.channel);
        let before = self.deps.core.state();
        let backup = {
            let target = target.clone();
            tokio::task::spawn_blocking(move || swap(&staged, &target)).await?
        }
        .map_err(|e| CoreError::from(e).context("replacing the core"))?;
        tracing::info!(%version, path = %target.display(), "core replaced");
        let restore_user_copy = || {
            let (target, backup) = (target.clone(), backup.clone());
            async move {
                tokio::task::spawn_blocking(move || restore(&target, backup.as_deref()))
                    .await?
                    .map_err(|e| CoreError::from(e).context("restoring the previous core"))
            }
        };

        // 服务也在用这个通道：交给服务登记为可信内核。Windows 上服务把新内核写到另一个文件，不用先停止内核
        let admin = self.service_admin(update.channel, version).await;
        if let Some(admin) = admin {
            self.progress.send_replace(UpgradeProgress::Authorizing { version: version.clone() });
            match admin.install_core(update.channel, target.clone()).await {
                Ok(Ran::Finished) => tracing::info!(%version, "the system service accepted the new core"),
                Ok(Ran::Manual(command)) => return Ok(Upgraded::Manual { command }),
                Err(e) => {
                    // 用户副本也换回去，与服务保持一致
                    restore_user_copy().await?;
                    return Err(failed(e, "handing the new core to the system service"));
                }
            }
        }

        if before.channel != update.channel || matches!(before.core, CoreState::Stopped | CoreState::Stopping) {
            return Ok(Upgraded::Done);
        }
        // 原来就启动失败的内核不回滚：新内核也许正好能修好它
        let was_running = before.core.is_running() || matches!(before.core, CoreState::Starting { .. });
        let error = match self.deps.core.restart().await {
            Ok(()) => return Ok(Upgraded::Done),
            // 用户在重启期间停止了内核
            Err(e) if e.is_cancelled() => return Ok(Upgraded::Done),
            Err(e) if !was_running => return Err(failed(e, "starting the new core")),
            Err(e) => e,
        };
        tracing::warn!("the new core failed to start, restoring the previous one: {error}");
        restore_user_copy().await?;
        if let Some(admin) = admin {
            self.restore_service(admin, update.channel).await;
        }
        if let Err(e) = self.deps.core.restart().await {
            tracing::warn!("the previous core failed to start too: {e}");
        }
        Err(CoreError::new(
            ErrorKind::CoreUpgrade,
            format!("the new core failed to start and the previous one was restored: {}", error.detail),
        ))
    }

    /// 新内核也要交给服务时返回 ServiceAdmin：服务可用，并且登记了这个通道的其他版本，
    /// 或者还没有登记、但按设置会经服务运行这个通道
    async fn service_admin(&self, channel: CoreChannel, version: &str) -> Option<&ServiceAdmin> {
        let admin = self.deps.service_admin.as_ref().filter(|admin| admin.program.is_file())?;
        let service = self.deps.service.as_ref()?;
        let state = self.deps.core.state();
        if state.service != ServiceHealth::Ready {
            return None;
        }
        let cores = service.cores().await.unwrap_or_else(|e| {
            tracing::warn!("cannot list the cores of the system service: {e}");
            Vec::new()
        });
        let wanted = match cores.into_iter().find(|(c, _)| *c == channel) {
            Some((_, trusted)) => trusted != version,
            None => self.prefers_service(),
        };
        wanted.then_some(admin)
    }

    /// 偏好服务模式，或者开启了 TUN
    fn prefers_service(&self) -> bool {
        self.deps.settings.get().core.prefer_service || self.deps.config.borrow().as_deref().is_some_and(wants_tun)
    }

    /// 新内核启动失败：服务里也换回旧内核，需要再次授权。没有换回时服务下次启动内核会失败，改为直接运行
    async fn restore_service(&self, admin: &ServiceAdmin, channel: CoreChannel) {
        let result = match self.deps.locator.resolve(channel).await {
            Ok(previous) => admin.install_core(channel, previous.path).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(Ran::Finished) => tracing::info!("the previous core is back in the system service"),
            Ok(Ran::Manual(_)) => {
                tracing::warn!("cannot restore the previous core in the system service: no authentication agent")
            }
            Err(e) => tracing::warn!("cannot restore the previous core in the system service: {e}"),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, ()>> {
        self.busy.try_lock().map_err(|_| CoreError::new(ErrorKind::CoreUpgrade, "a core update is already running"))
    }

    /// 用户在设置里指定的构建变体，没有指定时按 CPU 选择
    fn amd64_variant(&self) -> String {
        let settings = self.deps.settings.get();
        match settings.core.core_variant.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(v) if is_token(v) => v.to_owned(),
            Some(v) => {
                tracing::warn!(variant = v, "ignoring the invalid core variant");
                amd64_level().to_owned()
            }
            None => amd64_level().to_owned(),
        }
    }

    async fn download_and_stage(
        &self,
        package: &Package,
        version: &str,
        staging: &Path,
        token: &CancellationToken,
    ) -> Result<PathBuf> {
        let preferred = *self.preferred_source.lock();
        let mut errors = Vec::new();
        for (source_idx, candidate_url) in github_mirror_candidates(&package.url, &self.mirrors, preferred) {
            if token.is_cancelled() {
                return Err(CoreError::cancelled());
            }
            self.progress.send_replace(UpgradeProgress::Downloading {
                version: version.to_owned(),
                received: 0,
                total: None,
            });
            let mut sent = 0;
            let mut on_progress = |received: u64, total: Option<u64>| {
                if received == 0 || received >= sent + PROGRESS_STEP || Some(received) == total {
                    sent = received;
                    self.progress.send_replace(UpgradeProgress::Downloading {
                        version: version.to_owned(),
                        received,
                        total,
                    });
                }
            };
            let request = self.request(&candidate_url, PACKAGE_TIMEOUT, source_idx > 0);
            let bytes = match cancellable(
                token,
                self.downloader.download_bytes(&request, MAX_PACKAGE_BYTES, &mut on_progress),
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(e) if e.is_cancelled() => return Err(e),
                Err(e) => {
                    tracing::warn!(source = source_idx, package = %package.name, "core package download failed: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };

            self.progress.send_replace(UpgradeProgress::Installing { version: version.to_owned() });
            let (dir, format) = (staging.to_owned(), package.format);
            let staged = match tokio::task::spawn_blocking(move || stage(&bytes, format, &dir)).await? {
                Ok(path) => path,
                Err(e) => {
                    let cleanup_dir = staging.to_owned();
                    let _ = tokio::task::spawn_blocking(move || remove_dir(&cleanup_dir)).await;
                    tracing::warn!(source = source_idx, package = %package.name, "staging downloaded core failed: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };
            let found = match query_version(&staged).await {
                Ok(found) => found,
                Err(e) => {
                    let cleanup_dir = staging.to_owned();
                    let _ = tokio::task::spawn_blocking(move || remove_dir(&cleanup_dir)).await;
                    tracing::warn!(source = source_idx, package = %package.name, "checking downloaded core failed: {e}");
                    errors.push(e.detail);
                    continue;
                }
            };
            if found != *version {
                let cleanup_dir = staging.to_owned();
                let _ = tokio::task::spawn_blocking(move || remove_dir(&cleanup_dir)).await;
                let msg = format!("the downloaded core reports {found} instead of {version}");
                tracing::warn!(source = source_idx, package = %package.name, "{msg}");
                errors.push(msg);
                continue;
            }
            *self.preferred_source.lock() = source_idx;
            return Ok(staged);
        }
        Err(failed(
            CoreError::new(ErrorKind::CoreUpgrade, errors.join("; ")),
            format_args!("downloading {}", package.name),
        ))
    }

    /// 官方源在内核运行时优先走内核代理；镜像源优先直连
    fn request<'a>(&self, url: &'a str, timeout: Duration, is_mirror: bool) -> Request<'a> {
        let core_proxy = self.core_proxy();
        let preferred = if !is_mirror && core_proxy.is_some() { Strategy::CoreProxy } else { Strategy::Direct };
        Request { url, user_agent: None, timeout, accept_invalid_certs: false, preferred, core_proxy }
    }

    fn core_proxy(&self) -> Option<CoreProxy> {
        if !self.deps.core.state().core.is_running() {
            return None;
        }
        CoreProxy::from_config(self.deps.config.borrow().as_deref()?)
    }
}

/// 检查或安装结束（包括失败、取消）时回到 Idle
struct BackToIdle<'a>(&'a watch::Sender<UpgradeProgress>);

impl Drop for BackToIdle<'_> {
    fn drop(&mut self) {
        self.0.send_replace(UpgradeProgress::Idle);
    }
}

/// 下载、启动等步骤的错误都算作升级失败，取消除外
fn failed(e: CoreError, context: impl fmt::Display) -> CoreError {
    if e.is_cancelled() { e } else { CoreError::new(ErrorKind::CoreUpgrade, e.detail).context(context) }
}

fn damaged(what: impl fmt::Display) -> CoreError {
    CoreError::new(ErrorKind::CoreUpgrade, format!("the package is damaged: {what}"))
}

fn too_large() -> CoreError {
    CoreError::new(
        ErrorKind::CoreUpgrade,
        format!("the core in the package is larger than {} MiB", MAX_BINARY_BYTES >> 20),
    )
}

/// 从发行包中取出内核
pub fn extract(package: &[u8], format: PackageFormat) -> Result<Vec<u8>> {
    let binary = match format {
        // 解码器在结尾校验 CRC 和长度
        PackageFormat::Gz => read_limited(GzDecoder::new(package))?,
        PackageFormat::Zip => extract_zip(package)?,
    };
    if binary.is_empty() {
        return Err(damaged("the core is empty"));
    }
    Ok(binary)
}

fn read_limited(reader: impl Read) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(MAX_BINARY_BYTES + 1).read_to_end(&mut out).map_err(damaged)?;
    if out.len() as u64 > MAX_BINARY_BYTES {
        return Err(too_large());
    }
    Ok(out)
}

/// 取出第一个 `.exe`。发行包里只有这一个文件，不需要完整的 zip 实现；不支持 zip64
fn extract_zip(data: &[u8]) -> Result<Vec<u8>> {
    let tail = data.len().checked_sub(22).ok_or_else(|| damaged("not a zip file"))?;
    // 结尾记录后面可能跟着最长 64 KiB 的注释
    let eocd = (tail.saturating_sub(0xFFFF)..=tail)
        .rev()
        .find(|&at| data[at..at + 4] == EOCD)
        .ok_or_else(|| damaged("not a zip file"))?;
    let entries = le(data, eocd + 10, 2)?;
    let mut at = le(data, eocd + 16, 4)? as usize;
    for _ in 0..entries {
        if le(data, at, 4)? != CENTRAL_HEADER {
            return Err(damaged("bad central directory"));
        }
        let method = le(data, at + 10, 2)?;
        let crc = le(data, at + 16, 4)?;
        let packed = le(data, at + 20, 4)?;
        let size = le(data, at + 24, 4)?;
        let name_len = le(data, at + 28, 2)? as usize;
        let skip = (le(data, at + 30, 2)? + le(data, at + 32, 2)?) as usize;
        let offset = le(data, at + 42, 4)?;
        let name = bytes(data, at + 46, name_len)?;
        at += 46 + name_len + skip;

        let base = name.rsplit(|&b| b == b'/' || b == b'\\').next().unwrap_or(name);
        if !base.to_ascii_lowercase().ends_with(b".exe") {
            continue;
        }
        if [packed, size, offset].contains(&u32::MAX) {
            return Err(damaged("zip64 is not supported"));
        }
        if u64::from(size) > MAX_BINARY_BYTES {
            return Err(too_large());
        }
        let offset = offset as usize;
        if le(data, offset, 4)? != LOCAL_HEADER {
            return Err(damaged("bad local header"));
        }
        let start = offset + 30 + le(data, offset + 26, 2)? as usize + le(data, offset + 28, 2)? as usize;
        let raw = bytes(data, start, packed as usize)?;
        let binary = match method {
            0 => raw.to_vec(),
            8 => read_limited(DeflateDecoder::new(raw))?,
            other => return Err(damaged(format_args!("unsupported compression method {other}"))),
        };
        let mut sum = flate2::Crc::new();
        sum.update(&binary);
        if binary.len() != size as usize || sum.sum() != crc {
            return Err(damaged("checksum mismatch"));
        }
        return Ok(binary);
    }
    Err(CoreError::new(ErrorKind::CoreUpgrade, "the package does not contain an executable"))
}

fn bytes(data: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len).and_then(|end| data.get(at..end)).ok_or_else(|| damaged("truncated"))
}

/// 小端整数，`len` 为 2 或 4
fn le(data: &[u8], at: usize, len: usize) -> Result<u32> {
    Ok(bytes(data, at, len)?.iter().rev().fold(0, |n, &b| n << 8 | u32::from(b)))
}

/// 解压到暂存目录，返回内核的路径
fn stage(package: &[u8], format: PackageFormat, dir: &Path) -> Result<PathBuf> {
    let binary = extract(package, format)?;
    let context = |e: io::Error| CoreError::from(e).context(format!("writing {}", dir.display()));
    remove_dir(dir).map_err(context)?;
    fs::create_dir_all(dir).map_err(context)?;
    let path = dir.join(format!("maid-mihomo{EXE_SUFFIX}"));
    fs::write(&path, binary).map_err(context)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(context)?;
    }
    Ok(path)
}

fn is_transient_lock(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5)、ERROR_SHARING_VIOLATION (32)、ERROR_LOCK_VIOLATION (33)
        matches!(error.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

fn retry_busy<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        retry_busy_with(BUSY_RETRY_DELAYS_MS, std::thread::sleep, op)
    }
    #[cfg(not(windows))]
    {
        retry_busy_with(&[], |_| {}, op)
    }
}

fn retry_busy_with<T>(
    delays_ms: &[u64],
    mut sleep: impl FnMut(Duration),
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut delays = delays_ms.iter().copied();
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(e) if is_transient_lock(&e) => match delays.next() {
                Some(ms) => sleep(Duration::from_millis(ms)),
                None => return Err(e),
            },
            Err(e) => return Err(e),
        }
    }
}

fn remove_dir(dir: &Path) -> io::Result<()> {
    retry_busy(|| match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })
}

/// 用暂存的内核替换 `target`，旧文件改名为 `mihomo[.exe].old` 留作回滚。返回备份的路径
fn swap(staged: &Path, target: &Path) -> io::Result<Option<PathBuf>> {
    let backup = with_suffix(target, ".old");
    // 上次升级留下的备份
    retry_busy(|| match fs::remove_file(&backup) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    })?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let had_old = retry_busy(|| match fs::rename(target, &backup) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    })?;
    if let Err(e) = retry_busy(|| fs::rename(staged, target)) {
        if had_old {
            let _ = retry_busy(|| fs::rename(&backup, target));
        }
        return Err(e);
    }
    Ok(had_old.then_some(backup))
}

/// 换回旧内核；原来没有用户副本时删掉新内核，回到内置的内核
fn restore(target: &Path, backup: Option<&Path>) -> io::Result<()> {
    retry_busy(|| match backup {
        Some(backup) => fs::rename(backup, target),
        None => fs::remove_file(target),
    })
}

#[cfg(test)]
mod tests;
