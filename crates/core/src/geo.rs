//! Geo 数据（docs/02-core.md §10.1）：安装包不内置，内核第一次启动前从 meta-rules-dat 的发布下载到内核工作目录，
//! 用同一发布中的 `.sha256sum` 校验；之后由内核按 `geo-auto-update` 自己更新。也可以导入本地文件。
//!
//! 其中的 GeoLite 数据要求使用者及时换用新版本，冻结在安装包里的副本做不到这一点，所以不随程序分发。

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cm_config::fs::write_atomic;
use parking_lot::Mutex as SyncMutex;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard, watch};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::download::{Downloader, Request, Strategy};
use crate::task::cancellable;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// MaxMind DB，包括 MetaDB
    Mmdb,
    /// v2ray 的 GeoIPList / GeoSiteList
    Dat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GeoFile {
    /// 内核工作目录中的文件名；mihomo 查找时不区分大小写
    pub name: &'static str,
    /// meta-rules-dat 发布的文件名，与 mihomo 默认的 geox-url 相同，内核自动更新时换上的是同一份数据
    pub upstream: &'static str,
    /// 导入本地文件时还认这些文件名
    aliases: &'static [&'static str],
    format: Format,
}

pub const GEO_FILES: [GeoFile; 4] = [
    GeoFile {
        name: "Country.mmdb",
        upstream: "geoip.metadb",
        aliases: &["GeoLite2-Country.mmdb", "country.mmdb"],
        format: Format::Mmdb,
    },
    GeoFile { name: "ASN.mmdb", upstream: "GeoLite2-ASN.mmdb", aliases: &[], format: Format::Mmdb },
    GeoFile { name: "GeoIP.dat", upstream: "geoip.dat", aliases: &[], format: Format::Dat },
    GeoFile { name: "GeoSite.dat", upstream: "geosite.dat", aliases: &[], format: Format::Dat },
];

/// 数据的来源，关于页链接到这里
pub const PROJECT_URL: &str = "https://github.com/MetaCubeX/meta-rules-dat";

/// 依次尝试：GitHub 发布，jsDelivr 镜像
pub const SOURCES: [&str; 2] = [
    "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest",
    "https://cdn.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@release",
];

/// 目前最大的 GeoIP.dat 约 16 MiB
pub const MAX_FILE_BYTES: usize = 256 << 20;
const MAX_SUM_BYTES: usize = 1 << 10;
const SUM_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_TIMEOUT: Duration = Duration::from_secs(600);
/// 下载进度至少间隔这么多字节才通知一次
const PROGRESS_STEP: u64 = 256 << 10;
/// MaxMind DB 的元数据以这个标记开头，位于文件末尾 128 KiB 以内
const MMDB_MARKER: &[u8] = b"\xAB\xCD\xEFMaxMind.com";
const MMDB_METADATA_MAX: usize = 128 << 10;

impl GeoFile {
    fn accepts(&self, file_name: &str) -> bool {
        [self.name, self.upstream].iter().chain(self.aliases).any(|n| n.eq_ignore_ascii_case(file_name))
    }

    /// 粗略检查格式，挡住放错位置的文件
    fn check(&self, data: &[u8]) -> Result<()> {
        let ok = match self.format {
            Format::Mmdb => {
                let tail = &data[data.len().saturating_sub(MMDB_METADATA_MAX)..];
                tail.windows(MMDB_MARKER.len()).any(|w| w == MMDB_MARKER)
            }
            // 第一个字段是长度前缀的条目，tag 为 0x0A
            Format::Dat => data.first() == Some(&0x0A),
        };
        if ok {
            Ok(())
        } else {
            let format = match self.format {
                Format::Mmdb => "a MaxMind database",
                Format::Dat => "a v2ray geo list",
            };
            Err(CoreError::new(ErrorKind::GeoData, format!("{} must be {format}", self.name)))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GeoProgress {
    #[default]
    Idle,
    Downloading {
        file: &'static str,
        /// 从 0 开始
        index: usize,
        count: usize,
        received: u64,
        /// 服务器没有声明长度时为 None
        total: Option<u64>,
    },
    Importing,
}

/// 工作目录中的一个文件
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeoFileStatus {
    pub file: GeoFile,
    /// 已有的文件（文件名的大小写可能不同），或者要写入的位置
    pub path: PathBuf,
    /// 大小和修改时间，不存在时为 None
    pub present: Option<(u64, SystemTime)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// 只下载缺少的
    Missing,
    /// 全部重新下载
    All,
}

pub struct GeoData {
    home: PathBuf,
    sources: Vec<String>,
    downloader: Downloader,
    /// 上次成功的来源和策略，之后的文件先试它们：GitHub 连不上或者要走代理时只有第一个文件要等
    preferred: SyncMutex<(usize, Strategy)>,
    progress: watch::Sender<GeoProgress>,
    /// 下载和导入同一时间只进行一个
    busy: Mutex<()>,
}

impl GeoData {
    /// `home` 是内核工作目录
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            sources: SOURCES.iter().map(|s| (*s).to_owned()).collect(),
            downloader: Downloader::new(),
            preferred: SyncMutex::new((0, Strategy::Direct)),
            progress: watch::Sender::new(GeoProgress::Idle),
            busy: Mutex::new(()),
        }
    }

    /// 测试用：从别的地址下载
    #[doc(hidden)]
    pub fn with_sources(mut self, sources: impl IntoIterator<Item = String>) -> Self {
        self.sources = sources.into_iter().collect();
        self
    }

    pub fn subscribe(&self) -> watch::Receiver<GeoProgress> {
        self.progress.subscribe()
    }

    pub async fn status(&self) -> Result<Vec<GeoFileStatus>> {
        let home = self.home.clone();
        blocking(move || scan(&home)).await
    }

    /// 下载缺少的文件，正在下载或导入时等它结束。启动内核前调用
    pub async fn ensure(&self) -> Result<usize> {
        let busy = self.busy.lock().await;
        self.download_locked(busy, Scope::Missing, &CancellationToken::new()).await
    }

    /// 用户要求下载。正在下载或导入时失败
    pub async fn download(&self, scope: Scope, token: &CancellationToken) -> Result<usize> {
        let busy = self.lock()?;
        self.download_locked(busy, scope, token).await
    }

    /// 每个文件依次尝试各个来源，一个文件失败不影响其他文件，最后汇总错误。返回写入的文件数
    async fn download_locked(
        &self,
        _busy: MutexGuard<'_, ()>,
        scope: Scope,
        token: &CancellationToken,
    ) -> Result<usize> {
        let _idle = BackToIdle(&self.progress);
        let wanted: Vec<GeoFileStatus> =
            self.status().await?.into_iter().filter(|s| scope == Scope::All || s.present.is_none()).collect();
        if wanted.is_empty() {
            return Ok(0);
        }
        let names: Vec<_> = wanted.iter().map(|s| s.file.name).collect();
        tracing::info!(files = ?names, "downloading the geo data");
        let mut errors = Vec::new();
        let mut written = 0;
        for (index, status) in wanted.iter().enumerate() {
            let data = match cancellable(token, self.fetch(status.file, index, wanted.len())).await {
                Ok(data) => data,
                Err(e) if e.is_cancelled() => return Err(e),
                Err(e) => {
                    errors.push(e.detail);
                    continue;
                }
            };
            let path = status.path.clone();
            match blocking(move || write(&path, &data)).await {
                Ok(()) => written += 1,
                Err(e) => errors.push(format!("{}: {}", status.file.name, e.detail)),
            }
        }
        if errors.is_empty() {
            tracing::info!(written, "geo data downloaded");
            Ok(written)
        } else {
            Err(CoreError::new(ErrorKind::GeoData, errors.join("; ")))
        }
    }

    async fn fetch(&self, file: GeoFile, index: usize, count: usize) -> Result<Vec<u8>> {
        let (first, strategy) = *self.preferred.lock();
        let order = std::iter::once(first).chain((0..self.sources.len()).filter(|&i| i != first));
        let mut errors = Vec::new();
        for i in order {
            let Some(source) = self.sources.get(i) else { continue };
            let strategy = if i == first { strategy } else { Strategy::Direct };
            match self.fetch_from(source, strategy, file, index, count).await {
                Ok((data, strategy)) => {
                    *self.preferred.lock() = (i, strategy);
                    return Ok(data);
                }
                Err(e) if e.is_cancelled() => return Err(e),
                Err(e) => {
                    tracing::warn!(file = file.name, source = i, "cannot download the geo data: {e}");
                    errors.push(e.detail);
                }
            }
        }
        Err(CoreError::new(ErrorKind::GeoData, format!("{}: {}", file.name, errors.join("; "))))
    }

    /// 返回内容和成功的策略
    async fn fetch_from(
        &self,
        source: &str,
        strategy: Strategy,
        file: GeoFile,
        index: usize,
        count: usize,
    ) -> Result<(Vec<u8>, Strategy)> {
        let url = format!("{source}/{}", file.upstream);
        let sums_url = format!("{url}.sha256sum");
        let sums_req = request(&sums_url, SUM_TIMEOUT, strategy);
        let (sums, strategy) = self.downloader.download_bytes_via(&sums_req, MAX_SUM_BYTES, &mut |_, _| {}).await?;
        let expected = parse_sha256sum(&String::from_utf8_lossy(&sums), file.upstream).ok_or_else(|| {
            CoreError::new(ErrorKind::GeoData, format!("{}.sha256sum does not list the file", file.upstream))
        })?;

        let progress = |received, total| GeoProgress::Downloading { file: file.name, index, count, received, total };
        self.progress.send_replace(progress(0, None));
        let mut sent = 0;
        let mut on_progress = |received: u64, total: Option<u64>| {
            if received == 0 || received >= sent + PROGRESS_STEP || Some(received) == total {
                sent = received;
                self.progress.send_replace(progress(received, total));
            }
        };
        // 先用 sha256sum 成功的策略
        let (data, strategy) = self
            .downloader
            .download_bytes_via(&request(&url, FILE_TIMEOUT, strategy), MAX_FILE_BYTES, &mut on_progress)
            .await?;
        if !hex::encode(Sha256::digest(&data)).eq_ignore_ascii_case(&expected) {
            return Err(CoreError::new(ErrorKind::GeoData, format!("the sha256 of {} does not match", file.upstream)));
        }
        file.check(&data)?;
        Ok((data, strategy))
    }

    /// 按文件名认出各个文件，检查格式后写入工作目录。有一个文件不对时什么都不写。返回写入的文件名
    pub async fn import(&self, paths: Vec<PathBuf>) -> Result<Vec<&'static str>> {
        let _busy = self.lock()?;
        let _idle = BackToIdle(&self.progress);
        self.progress.send_replace(GeoProgress::Importing);
        let home = self.home.clone();
        let imported = blocking(move || import(&home, &paths)).await?;
        tracing::info!(files = ?imported, "geo data imported");
        Ok(imported)
    }

    fn lock(&self) -> Result<MutexGuard<'_, ()>> {
        self.busy.try_lock().map_err(|_| CoreError::new(ErrorKind::GeoData, "the geo data is already being updated"))
    }
}

fn request(url: &str, timeout: Duration, preferred: Strategy) -> Request<'_> {
    Request { url, user_agent: None, timeout, accept_invalid_certs: false, preferred, core_proxy: None }
}

/// 结束（包括失败、取消）时回到 Idle
struct BackToIdle<'a>(&'a watch::Sender<GeoProgress>);

impl Drop for BackToIdle<'_> {
    fn drop(&mut self) {
        self.0.send_replace(GeoProgress::Idle);
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

/// `sha256sum` 的格式：`<hex>  <文件名>`，二进制模式的文件名前有 `*`
fn parse_sha256sum(text: &str, name: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.trim().split_once(char::is_whitespace))
        .find(|(_, file)| file.trim_start().trim_start_matches('*') == name)
        .map(|(sha256, _)| sha256.to_owned())
        .filter(|sha256| sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 每个文件已有的位置（不区分大小写）和状态
fn scan(home: &Path) -> Result<Vec<GeoFileStatus>> {
    let context = |e: io::Error| CoreError::from(e).context(format!("reading {}", home.display()));
    let mut names = Vec::new();
    match fs::read_dir(home) {
        Ok(entries) => {
            for entry in entries {
                names.push(entry.map_err(context)?.file_name());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(context(e)),
    }
    let status = GEO_FILES.map(|file| {
        let found = names.iter().find(|n| n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(file.name)));
        let path = home.join(found.map_or(OsStr::new(file.name), |n| n.as_os_str()));
        let present = fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| (m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        GeoFileStatus { file, path, present }
    });
    Ok(status.into())
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    let context = |e: io::Error| CoreError::from(e).context(format!("writing {}", path.display()));
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(context)?;
    }
    write_atomic(path, data, false).map_err(context)
}

fn import(home: &Path, paths: &[PathBuf]) -> Result<Vec<&'static str>> {
    let mut picked: Vec<(GeoFile, Vec<u8>)> = Vec::new();
    for path in paths {
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        let Some(file) = GEO_FILES.iter().find(|f| f.accepts(&name)) else {
            let known: Vec<_> = GEO_FILES.iter().map(|f| f.name).collect();
            return Err(CoreError::new(
                ErrorKind::GeoData,
                format!("{name} is not a geo data file; expected {}", known.join(", ")),
            ));
        };
        if picked.iter().any(|(f, _)| f == file) {
            return Err(CoreError::new(ErrorKind::GeoData, format!("more than one file for {}", file.name)));
        }
        let data = read_limited(path).map_err(|e| CoreError::from(e).context(format!("reading {}", path.display())))?;
        file.check(&data)?;
        picked.push((*file, data));
    }
    let status = scan(home)?;
    for (file, data) in &picked {
        let target = status.iter().find(|s| s.file == *file).map_or_else(|| home.join(file.name), |s| s.path.clone());
        write(&target, data)?;
    }
    Ok(picked.iter().map(|(f, _)| f.name).collect())
}

fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)?.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_FILE_BYTES {
        return Err(io::Error::other(format!("the file is larger than {} MiB", MAX_FILE_BYTES >> 20)));
    }
    Ok(data)
}

#[cfg(test)]
mod tests;
