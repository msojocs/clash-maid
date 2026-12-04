//! 本地 IPC 端点的命名与访问控制：内核控制器（docs/02-core.md §7.1）和单实例（docs/07-platform.md §6.2）共用。
//!
//! Linux 上靠 socket 所在目录的 0700 权限，Windows 上靠管道的 DACL，都只允许当前用户访问。

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `sun_path` 在 Linux 上是 108 字节，在 macOS 上是 104 字节，均含结尾的 0
#[cfg(target_os = "macos")]
const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
const MAX_SOCKET_PATH: usize = 107;

/// `<runtime_dir>/<file>`；路径太长时退到 `/tmp/clash-maid-<uid>-<数据目录哈希>/<file>`
pub fn socket_path(runtime_dir: &Path, data_dir: &Path, uid: u32, file: &str) -> PathBuf {
    let preferred = runtime_dir.join(file);
    if preferred.as_os_str().len() <= MAX_SOCKET_PATH {
        return preferred;
    }
    let hash = short_hash(&[data_dir.as_os_str().as_encoded_bytes()]);
    PathBuf::from(format!("/tmp/clash-maid-{uid}-{hash}")).join(file)
}

/// `\\.\pipe\clash-maid-<kind>-<hash>`：同一用户的不同数据目录（开发版、便携版）使用不同的管道
pub fn pipe_name(kind: &str, sid: &str, data_dir: &Path) -> String {
    let hash = short_hash(&[sid.as_bytes(), &[0], data_dir.as_os_str().as_encoded_bytes()]);
    format!(r"\\.\pipe\clash-maid-{kind}-{hash}")
}

/// 只允许指定用户和 SYSTEM 访问，不继承父对象的 ACE
pub fn owner_only_sddl(sid: &str) -> String {
    format!("D:PAI(A;;GA;;;{sid})(A;;GA;;;SY)")
}

fn short_hash(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hex::encode(&hasher.finalize()[..4])
}

#[cfg(unix)]
pub fn current_uid() -> u32 {
    // SAFETY: getuid 没有前置条件
    unsafe { libc::getuid() }
}

/// 目录不存在时以 0700 创建；已存在时必须是本用户拥有的真实目录（不是符号链接），并收紧为 0700
#[cfg(unix)]
pub fn prepare_socket_dir(dir: &Path) -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() || meta.uid() != current_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} exists but is not a directory owned by the current user", dir.display()),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Err(e) => return Err(e),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// 由 SDDL 生成的安全属性，用于创建命名管道
#[cfg(windows)]
pub(crate) struct SecurityAttributes {
    attrs: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
}

// SAFETY: 安全描述符是 LocalAlloc 分配的普通内存，创建后只读
#[cfg(windows)]
unsafe impl Send for SecurityAttributes {}
#[cfg(windows)]
unsafe impl Sync for SecurityAttributes {}

#[cfg(windows)]
impl SecurityAttributes {
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

        let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: sddl 以 0 结尾，descriptor 是有效的输出指针，不需要长度
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            attrs: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
        })
    }

    /// 传给 `CreateNamedPipeW` 等接口；在 self 存活期间有效
    pub fn as_ptr(&self) -> *mut std::ffi::c_void {
        (&raw const self.attrs).cast_mut().cast()
    }
}

#[cfg(windows)]
impl Drop for SecurityAttributes {
    fn drop(&mut self) {
        // SAFETY: 描述符由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配，只释放一次
        unsafe { windows_sys::Win32::Foundation::LocalFree(self.attrs.lpSecurityDescriptor) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_fallback() {
        let short = socket_path(Path::new("/run/user/1000/clash-maid"), Path::new("/d"), 1000, "mihomo.sock");
        assert_eq!(short, Path::new("/run/user/1000/clash-maid/mihomo.sock"));

        let long_dir = format!("/home/{}/data/run", "x".repeat(100));
        let a = socket_path(Path::new(&long_dir), Path::new("/home/a"), 1000, "mihomo.sock");
        let b = socket_path(Path::new(&long_dir), Path::new("/home/b"), 1000, "mihomo.sock");
        assert!(a.to_string_lossy().starts_with("/tmp/clash-maid-1000-"), "{}", a.display());
        assert_ne!(a, b);
        assert!(a.as_os_str().len() <= MAX_SOCKET_PATH);
        // 同一数据目录的不同 socket 在同一个目录里
        let c = socket_path(Path::new(&long_dir), Path::new("/home/a"), 1000, "instance.sock");
        assert_eq!(a.parent(), c.parent());
    }

    #[test]
    fn pipe_names() {
        let data = Path::new(r"C:\Users\a\AppData\Roaming\clash-maid");
        let a = pipe_name("mihomo", "S-1-5-21-1", data);
        assert!(a.starts_with(r"\\.\pipe\clash-maid-mihomo-"));
        assert_eq!(a.len(), r"\\.\pipe\clash-maid-mihomo-".len() + 8);
        assert_ne!(a, pipe_name("mihomo", "S-1-5-21-2", data));
        assert_eq!(owner_only_sddl("S-1-5-21-1"), "D:PAI(A;;GA;;;S-1-5-21-1)(A;;GA;;;SY)");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_rejects_foreign_entries() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run");
        prepare_socket_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        prepare_socket_dir(&dir).unwrap();

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(prepare_socket_dir(&link).is_err());

        let file = tmp.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(prepare_socket_dir(&file).is_err());
    }
}
