//! 文件工具：原子写入、按权限创建目录、不跟随符号链接

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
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
        open_dir(path)?.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// 打开目录本身，最后一级是符号链接或者不是目录时失败。之后经这个句柄修改权限，
/// 检查之后路径被换成符号链接也不会改到别处
#[cfg(unix)]
pub fn open_dir(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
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

/// 提权运行时读取普通用户指定的文件：只接受普通文件，不跟随最后一级的符号链接（Windows 上为重解析点），
/// 不会卡在 FIFO 上，超过 `max` 字节视为错误
pub fn read_untrusted(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt as _;
        meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    if !meta.is_file() || reparse {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} is not a regular file", path.display())));
    }
    let too_large = || io::Error::new(io::ErrorKind::InvalidInput, format!("{} is too large", path.display()));
    if meta.len() > max {
        return Err(too_large());
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    // 文件可能在读取期间变大
    file.take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(too_large());
    }
    Ok(data)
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
        assert!(open_dir(&dir.path().join("link")).is_err());
        assert!(!outside.path().join("x").exists());
        create_subdirs(dir.path(), Path::new("a/b"), 0o700).unwrap();
        assert!(dir.path().join("a/b").is_dir());
    }

    #[test]
    fn reads_only_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        fs::write(&file, "1234").unwrap();
        assert_eq!(read_untrusted(&file, 4).unwrap(), b"1234");
        assert!(read_untrusted(&file, 3).is_err());
        assert!(read_untrusted(dir.path(), 4).is_err());
        assert!(read_untrusted(&dir.path().join("missing"), 4).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(read_untrusted(&link, 4).is_err());
            // 没有写者的 FIFO 不会卡住
            let fifo = dir.path().join("fifo");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: c 是以 NUL 结尾的路径
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert!(read_untrusted(&fifo, 4).is_err());
        }
    }
}
