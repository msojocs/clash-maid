//! 可信内核（docs/03-service.md §4 第 1 条）：只执行 `cores/` 中、在 manifest 登记过 sha256 的内核，
//! 每次启动前重新计算 hash。manifest 只由需要提权的 `install` / `core install` 写入。

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use cg_service_ipc::{CoreChannel, CoreInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fsutil;
use crate::layout::Layout;

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub cores: BTreeMap<CoreChannel, Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// `cores/` 下的文件名
    pub file: String,
    pub sha256: String,
    pub version: String,
}

#[derive(Debug)]
pub struct TrustedCore {
    pub path: PathBuf,
    pub version: String,
    /// 计算 hash 时打开的文件，内核运行期间一直持有。Windows 上打开时不允许别人写入、删除或改名，
    /// mihomo 自带的 `POST /upgrade` 因此无法替换可信内核；Linux 上由 unit 的 `ReadOnlyPaths=` 保证
    pub pin: File,
}

impl Manifest {
    pub fn load(layout: &Layout) -> io::Result<Self> {
        match fs::read(layout.manifest()) {
            Ok(data) => serde_json::from_slice(&data).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, layout: &Layout) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        fsutil::write_atomic(&layout.manifest(), &data, 0o644)
    }

    pub fn list(&self) -> Vec<CoreInfo> {
        self.cores
            .iter()
            .map(|(channel, e)| CoreInfo { channel: *channel, version: e.version.clone(), sha256: e.sha256.clone() })
            .collect()
    }

    /// 登记过、hash 一致的内核；系统模式下还要求文件和目录不能被普通用户改写
    pub fn verify(&self, layout: &Layout, channel: CoreChannel) -> Result<TrustedCore, String> {
        let entry =
            self.cores.get(&channel).ok_or_else(|| format!("no trusted {} core is installed", channel.as_str()))?;
        if !is_plain_name(&entry.file) {
            return Err(format!("invalid core file name {:?} in the manifest", entry.file));
        }
        let path = layout.cores.join(&entry.file);
        if !layout.dev {
            for p in [&layout.cores, &path] {
                check_protected(p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
        }
        let read = || {
            let mut pin = open_pinned(&path)?;
            sha256_reader(&mut pin).map(|hash| (pin, hash))
        };
        let (pin, actual) = read().map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if !actual.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!("{} does not match the hash in the manifest", path.display()));
        }
        Ok(TrustedCore { path, version: entry.version.clone(), pin })
    }
}

/// 可信内核目录中某个通道的文件名
pub fn core_file(channel: CoreChannel) -> String {
    format!("{}{}", channel.as_str(), std::env::consts::EXE_SUFFIX)
}

/// 把内核复制进可信目录并登记。hash 算的是复制后的文件，复制期间源文件被替换也会被发现
pub async fn install(layout: &Layout, channel: CoreChannel, from: &Path, sha256: &str) -> io::Result<Entry> {
    fsutil::create_dir(&layout.cores, 0o755)?;
    let file = core_file(channel);
    let target = layout.cores.join(&file);
    let staged = layout.cores.join(format!(".{file}.new"));
    fsutil::remove_if_exists(&staged)?;
    fsutil::write_atomic(&staged, &fs::read(from)?, 0o755)?;
    let actual = sha256_file(&staged)?;
    if !actual.eq_ignore_ascii_case(sha256) {
        let _ = fs::remove_file(&staged);
        return Err(io::Error::other(format!("the sha256 of {} is {actual}, expected {sha256}", from.display())));
    }
    let version = match version(&staged).await {
        Ok(version) => version,
        Err(e) => {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }
    };
    fs::rename(&staged, &target)?;
    let entry = Entry { file, sha256: actual, version };
    let mut manifest = Manifest::load(layout)?;
    manifest.cores.insert(channel, entry.clone());
    manifest.save(layout)?;
    Ok(entry)
}

/// `mihomo -v` 输出的版本号，例如 `v1.19.13`、`alpha-1a2b3c4`
pub async fn version(binary: &Path) -> io::Result<String> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("-v").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    crate::process::harden(&mut cmd);
    let run = async { crate::process::spawn(&mut cmd).await?.wait_with_output().await };
    let output = tokio::time::timeout(VERSION_TIMEOUT, run)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "mihomo -v timed out"))??;
    parse_version(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| io::Error::other(format!("{} is not a mihomo binary", binary.display())))
}

fn parse_version(output: &str) -> Option<String> {
    let line = output.lines().find(|l| l.contains("Meta"))?;
    let mut words = line.split_whitespace();
    words.find(|w| *w == "Meta")?;
    words.next().map(str::to_owned)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(&mut File::open(path)?)
}

fn sha256_reader(file: &mut File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Windows 上只与读者共享（启动进程时映像文件按读和执行打开，不受影响）
fn open_pinned(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    options.open(path)
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

/// 归 root 所有，且组和其他用户不可写（Windows 上由安装时设置的 ACL 保证）
#[cfg(unix)]
fn check_protected(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("is a symbolic link".into());
    }
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err("must be owned by root and not writable by other users".into());
    }
    Ok(())
}

#[cfg(windows)]
fn check_protected(_: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn fake_core(dir: &Path) -> PathBuf {
        let path = dir.join("download");
        fs::write(&path, "#!/bin/sh\necho 'Mihomo Meta v1.19.13 linux amd64 with go1.24.5'\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn installs_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(&dir.path().join("svc"));
        let from = fake_core(dir.path());
        let sha = sha256_file(&from).unwrap();

        assert!(install(&layout, CoreChannel::Stable, &from, &"0".repeat(64)).await.is_err());
        assert!(Manifest::load(&layout).unwrap().cores.is_empty());

        let entry = install(&layout, CoreChannel::Stable, &from, &sha.to_uppercase()).await.unwrap();
        assert_eq!((entry.file.as_str(), entry.version.as_str()), ("mihomo", "v1.19.13"));
        let manifest = Manifest::load(&layout).unwrap();
        let core = manifest.verify(&layout, CoreChannel::Stable).unwrap();
        assert_eq!(core.path, layout.cores.join("mihomo"));
        assert_eq!(manifest.list()[0].sha256, sha);
        assert!(manifest.verify(&layout, CoreChannel::Alpha).unwrap_err().contains("no trusted"));

        // 被替换后不再可信
        fs::write(&core.path, "#!/bin/sh\necho evil\n").unwrap();
        assert!(manifest.verify(&layout, CoreChannel::Stable).unwrap_err().contains("does not match"));

        // manifest 里的文件名不能跳出目录
        let mut bad = manifest.clone();
        bad.cores.get_mut(&CoreChannel::Stable).unwrap().file = "../download".into();
        assert!(bad.verify(&layout, CoreChannel::Stable).unwrap_err().contains("invalid core file name"));

        // 系统模式下要求归 root 所有
        let mut system = layout.clone();
        system.dev = false;
        assert!(manifest.verify(&system, CoreChannel::Stable).unwrap_err().contains("owned by root"));
    }

    #[tokio::test]
    async fn rejects_other_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(&dir.path().join("svc"));
        let from = dir.path().join("sh");
        fs::write(&from, "#!/bin/sh\necho hello\n").unwrap();
        fs::set_permissions(&from, fs::Permissions::from_mode(0o755)).unwrap();
        let sha = sha256_file(&from).unwrap();
        let e = install(&layout, CoreChannel::Alpha, &from, &sha).await.unwrap_err();
        assert!(e.to_string().contains("not a mihomo binary"), "{e}");
        assert!(!layout.cores.join("mihomo-alpha").exists());
        assert_eq!(fs::read_dir(&layout.cores).unwrap().count(), 0);
    }
}
