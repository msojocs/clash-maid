//! 内核二进制的定位（docs/02-core.md §1.1）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use cg_config::settings::CoreChannel;
use parking_lot::Mutex;
use tokio::process::Command;

use crate::error::{CoreError, ErrorKind, Result};

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

pub const EXE_SUFFIX: &str = std::env::consts::EXE_SUFFIX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreSource {
    /// 随安装包内置
    Bundled,
    /// 用户升级后的副本：`<data>/cores/<channel>/`
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreBinary {
    pub path: PathBuf,
    pub version: String,
    pub source: CoreSource,
    pub mtime: Option<SystemTime>,
}

pub struct CoreLocator {
    cores_dir: PathBuf,
    bundled_dirs: Vec<PathBuf>,
    /// path → (mtime, 版本)。文件被替换后 mtime 变化，缓存自然失效
    versions: Mutex<HashMap<PathBuf, (Option<SystemTime>, Option<String>)>>,
}

impl CoreLocator {
    /// `bundled_dirs` 依次查找内置内核，例如 `<install>/cores`
    pub fn new(cores_dir: PathBuf, bundled_dirs: Vec<PathBuf>) -> Self {
        Self { cores_dir, bundled_dirs, versions: Mutex::new(HashMap::new()) }
    }

    /// 用户副本可执行、能输出版本号、且版本不低于内置副本时使用用户副本，否则用内置副本
    pub async fn resolve(&self, channel: CoreChannel) -> Result<CoreBinary> {
        let user = self.user_path(channel);
        let bundled = self.bundled_path(channel);

        let user = match is_executable(&user) {
            true => self.probe(&user, CoreSource::User).await,
            false => None,
        };
        let bundled = match &bundled {
            Some(path) => self.probe(path, CoreSource::Bundled).await,
            None => None,
        };
        match (user, bundled) {
            (Some(u), b) if prefer_user(&u.version, b.as_ref().map(|b| b.version.as_str())) => Ok(u),
            (u, Some(b)) => {
                if let Some(u) = u {
                    tracing::info!(user = %u.version, bundled = %b.version, "user core is older than the bundled one");
                }
                Ok(b)
            }
            (None, None) => Err(CoreError::new(
                ErrorKind::CoreNotFound,
                format!(
                    "no usable mihomo binary for the {} channel (looked in {} and {})",
                    channel.as_str(),
                    self.user_path(channel).display(),
                    self.bundled_dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", ")
                ),
            )),
            (Some(_), None) => unreachable!("handled by the first arm"),
        }
    }

    /// `<data>/cores/<channel>/maid-mihomo[.exe]`，内核升级写到这里
    pub fn user_path(&self, channel: CoreChannel) -> PathBuf {
        self.cores_dir.join(channel.as_str()).join(format!("maid-mihomo{EXE_SUFFIX}"))
    }

    fn bundled_path(&self, channel: CoreChannel) -> Option<PathBuf> {
        let name = match channel {
            CoreChannel::Stable => format!("maid-mihomo{EXE_SUFFIX}"),
            CoreChannel::Alpha => format!("maid-mihomo-alpha{EXE_SUFFIX}"),
        };
        self.bundled_dirs.iter().map(|d| d.join(&name)).find(|p| is_executable(p))
    }

    async fn probe(&self, path: &Path, source: CoreSource) -> Option<CoreBinary> {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let cached = self.versions.lock().get(path).filter(|(m, _)| *m == mtime).map(|(_, v)| v.clone());
        let version = match cached {
            Some(v) => v,
            None => {
                let v = match query_version(path).await {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::warn!(path = %path.display(), "cannot query the core version: {e}");
                        None
                    }
                };
                self.versions.lock().insert(path.to_owned(), (mtime, v.clone()));
                v
            }
        };
        Some(CoreBinary { path: path.to_owned(), version: version?, source, mtime })
    }
}

/// 运行 `mihomo -v`，取版本号
pub async fn query_version(path: &Path) -> Result<String> {
    let mut cmd = Command::new(path);
    cmd.arg("-v").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    cg_platform::process::harden_sidecar(&mut cmd);
    let run = async { cg_platform::process::spawn(&mut cmd).await?.wait_with_output().await };
    let output = tokio::time::timeout(VERSION_TIMEOUT, run)
        .await
        .map_err(|_| CoreError::new(ErrorKind::CoreNotFound, format!("{} -v timed out", path.display())))??;
    let text = String::from_utf8_lossy(&output.stdout);
    parse_version(&text).ok_or_else(|| {
        CoreError::new(
            ErrorKind::CoreNotFound,
            format!("unexpected output from {} -v: {}", path.display(), text.trim()),
        )
    })
}

/// `Mihomo Meta v1.19.13 linux amd64 with go1.24.5 …` → `v1.19.13`；
/// Alpha 版输出 `alpha-1a2b3c4`
pub fn parse_version(output: &str) -> Option<String> {
    let line = output.lines().find(|l| l.contains("Meta"))?;
    let mut words = line.split_whitespace();
    words.find(|w| *w == "Meta")?;
    words.next().map(str::to_owned)
}

/// 两边都是 `vX.Y.Z` 时比较版本号；任一方不是（Alpha 版）或者没有内置副本时，用户副本优先
pub fn prefer_user(user: &str, bundled: Option<&str>) -> bool {
    match (semver(user), bundled.and_then(semver)) {
        (Some(u), Some(b)) => u >= b,
        _ => true,
    }
}

pub(crate) fn semver(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.strip_prefix('v').unwrap_or(v);
    let mut parts = v.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // 1.19.13-rc1 之类只取数字部分
    let patch = parts.next()?;
    let patch = patch.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    Some((major, minor, patch))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            parse_version("Mihomo Meta v1.19.13 linux amd64 with go1.24.5 Mon Aug 11 2025\nUse tags: with_gvisor\n")
                .as_deref(),
            Some("v1.19.13")
        );
        assert_eq!(parse_version("Mihomo Meta alpha-1a2b3c4 windows amd64").as_deref(), Some("alpha-1a2b3c4"));
        assert_eq!(parse_version("something else"), None);

        assert!(prefer_user("v1.19.13", Some("v1.19.2")));
        assert!(prefer_user("v1.19.2", Some("v1.19.2")));
        assert!(!prefer_user("v1.18.10", Some("v1.19.0")));
        assert!(prefer_user("alpha-1a2b3c4", Some("v1.19.0")));
        assert!(prefer_user("v1.0.0", Some("alpha-x")));
        assert!(prefer_user("v1.0.0", None));
        assert_eq!(semver("v1.20.0-rc1"), Some((1, 20, 0)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolves_user_copy_first() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let write_fake = |path: &Path, version: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("#!/bin/sh\necho 'Mihomo Meta {version} linux amd64'\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let bundled_dir = tmp.path().join("install/cores");
        let locator =
            CoreLocator::new(tmp.path().join("data/cores"), vec![tmp.path().join("nope"), bundled_dir.clone()]);

        let e = locator.resolve(CoreChannel::Stable).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::CoreNotFound);

        write_fake(&bundled_dir.join("maid-mihomo"), "v1.19.2");
        let b = locator.resolve(CoreChannel::Stable).await.unwrap();
        assert_eq!((b.source, b.version.as_str()), (CoreSource::Bundled, "v1.19.2"));
        assert!(locator.resolve(CoreChannel::Alpha).await.is_err());

        let user = locator.user_path(CoreChannel::Stable);
        write_fake(&user, "v1.18.0");
        assert_eq!(locator.resolve(CoreChannel::Stable).await.unwrap().source, CoreSource::Bundled);

        // 更新副本后 mtime 改变，缓存失效
        std::thread::sleep(Duration::from_millis(20));
        write_fake(&user, "v1.20.0");
        let u = locator.resolve(CoreChannel::Stable).await.unwrap();
        assert_eq!((u.source, u.version.as_str()), (CoreSource::User, "v1.20.0"));
    }
}
