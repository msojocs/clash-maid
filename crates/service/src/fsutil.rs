//! 文件工具：原子写入、按权限创建目录、不跟随符号链接

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

/// 先写同目录下的临时文件再改名，读者不会看到写了一半的文件；`mode` 只在 Unix 上生效
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent directory"))?;
    let name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode).custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 创建目录（含上级）并把它本身的权限设成 `mode`；已存在的符号链接视为错误
pub fn create_dir(path: &Path, mode: u32) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is not a directory", path.display())));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)?,
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// 状态目录这类只有服务能访问的目录：Unix 上为 0700；Windows 系统模式下只允许 SYSTEM 和 Administrators
pub fn create_private_dir(path: &Path, dev: bool) -> io::Result<()> {
    #[cfg(windows)]
    if !dev {
        return crate::winsec::create_private_dir(path);
    }
    let _ = dev;
    create_dir(path, 0o700)
}

/// 在 `base` 下逐级创建相对路径 `rel` 的各级目录，每一级都必须是真实目录而不是符号链接
pub fn create_subdirs(base: &Path, rel: &Path, mode: u32) -> io::Result<()> {
    let mut dir = base.to_owned();
    for part in rel.components() {
        dir.push(part);
        create_dir(&dir, mode)?;
    }
    Ok(())
}

pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        write_atomic(&path, b"1", 0o600).unwrap();
        write_atomic(&path, b"22", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"22");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert!(create_subdirs(dir.path(), Path::new("link/x"), 0o700).is_err());
        assert!(!outside.path().join("x").exists());
        create_subdirs(dir.path(), Path::new("a/b"), 0o700).unwrap();
        assert!(dir.path().join("a/b").is_dir());
    }
}
