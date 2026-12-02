//! 文件写入工具：原子替换、`.bak` 备份、仅当前用户可读写的权限。

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `a/b.yaml` + `.bak` → `a/b.yaml.bak`
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

pub fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

/// 先写 `<file>.tmp` 并 fsync，再 rename 覆盖原文件。`backup` 为真时把旧文件保留为 `<file>.bak`。
/// 文件以 0600 创建（Unix）。
pub fn write_atomic(path: &Path, data: &[u8], backup: bool) -> io::Result<()> {
    let tmp = with_suffix(path, ".tmp");
    // 上次崩溃留下的 tmp 可能带着别的权限，删掉重建
    remove_if_exists(&tmp)?;
    let mut file = create_private(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);

    if backup && path.exists() {
        fs::copy(path, backup_path(path))?;
    }
    // Windows 上 std 的 rename 使用 MoveFileExW(MOVEFILE_REPLACE_EXISTING)，可以覆盖已有文件
    fs::rename(&tmp, path)?;
    sync_parent(path);
    Ok(())
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// rename 之后同步目录项，保证掉电后新文件名可见。失败不影响结果。
fn sync_parent(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 创建目录（含父目录），Unix 上权限为 0700。已存在的目录也会收紧权限。
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    fs::create_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_keeps_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.yaml");
        write_atomic(&path, b"one", true).unwrap();
        assert!(!backup_path(&path).exists());
        write_atomic(&path, b"two", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read(backup_path(&path)).unwrap(), b"one");
        assert!(!with_suffix(&path, ".tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn files_and_dirs_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("x/y");
        create_private_dir(&sub).unwrap();
        assert_eq!(fs::metadata(&sub).unwrap().permissions().mode() & 0o777, 0o700);
        let path = sub.join("f");
        write_atomic(&path, b"secret", false).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
