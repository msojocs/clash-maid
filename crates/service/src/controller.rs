//! 控制器通道（docs/03-service.md §5）。
//!
//! Linux 上 mihomo 绑定 socket 时先 unlink、再 bind、最后 chmod 0666（跟随符号链接），所以 socket 所在目录
//! 必须归 root 所有、所有者不可写；所有者只获得搜索权限，用来连接 socket。Windows 上管道的访问控制由
//! 启动内核时的 `LISTEN_NAMEDPIPE_SDDL` 完成，这里不需要准备。

use std::io;

use cm_service_ipc::ControllerAddr;

use crate::layout::Layout;
use crate::users::UserId;

/// 准备所有者的控制器地址
pub fn prepare(layout: &Layout, user: &UserId) -> io::Result<ControllerAddr> {
    #[cfg(unix)]
    {
        use crate::fsutil;
        // 普通用户可以穿过 owners/ 进入自己的目录，但不能列出别人的 uid
        fsutil::create_dir(&layout.run, 0o755)?;
        fsutil::create_dir(&layout.run.join("owners"), if layout.dev { 0o700 } else { 0o711 })?;
        let dir = layout.owner_run(user);
        fsutil::create_dir(&dir, 0o700)?;
        if !layout.dev {
            restrict(&dir, user.uid())?;
        }
    }
    Ok(layout.controller(user))
}

/// Linux：`root:root 0700` 加 POSIX ACL `u:<uid>:--x`，不支持 ACL 时退化为 `root:<私有主组> 0750`。
/// macOS：`root:wheel 0700` 加 NFSv4 ACL `user:<name> allow search`（macOS 用户主组都是共享的 `staff`）。
#[cfg(unix)]
fn restrict(dir: &std::path::Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    // 检查和修改都经同一个句柄进行
    let file = crate::fsutil::open_dir(dir)?;
    if file.metadata()?.uid() != 0 {
        return Err(io::Error::other(format!("{} is not owned by root", dir.display())));
    }
    #[cfg(target_os = "linux")]
    {
        match set_acl(&file, uid) {
            Ok(()) => return Ok(()),
            Err(e) if e.raw_os_error() != Some(libc::EOPNOTSUPP) => return Err(e),
            Err(_) => tracing::info!("{} does not support ACLs, using the owner's group instead", dir.display()),
        }
        let gid = private_group(uid)?;
        std::os::unix::fs::fchown(&file, Some(0), Some(gid))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o750))
    }
    #[cfg(target_os = "macos")]
    {
        file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        set_macos_acl(dir, uid)
    }
}

#[cfg(target_os = "macos")]
fn set_macos_acl(dir: &std::path::Path, uid: u32) -> io::Result<()> {
    let user = username(uid)?;
    // 清理旧 ACL，避免重复追加；没有 ACL 时 chmod -N 返回非零，忽略
    let _ = std::process::Command::new("/bin/chmod").arg("-N").arg(dir).output();
    let rule = format!("user:{user} allow search");
    let output = std::process::Command::new("/bin/chmod").args(["+a", rule.as_str()]).arg(dir).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("chmod +a failed for {}: {}", dir.display(), stderr.trim())));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn username(uid: u32) -> io::Result<String> {
    use std::ffi::CStr;

    let mut buf = vec![0u8; 16 << 10];
    // SAFETY: passwd 由 libc 填写，指针指向 buf，在 buf 释放前读取
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut result);
        if result.is_null() || pwd.pw_name.is_null() {
            return Err(io::Error::other(format!("user {uid} cannot be looked up")));
        }
        let name = CStr::from_ptr(pwd.pw_name).to_str().map_err(|_| io::Error::other("username is not UTF-8"))?;
        Ok(name.to_owned())
    }
}

/// 写 `system.posix_acl_access`：`u::rwx, u:<uid>:--x, g::---, m::--x, o::---`。
/// 直接使用内核的二进制格式（版本号，然后按标签排序的 `{tag: u16, perm: u16, id: u32}`，小端），不依赖 libacl
#[cfg(target_os = "linux")]
fn set_acl(file: &std::fs::File, uid: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;

    const VERSION: u32 = 2;
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const UNDEFINED: u32 = u32::MAX;

    let entries = [
        (USER_OBJ, 7u16, UNDEFINED),
        (USER, 1, uid),
        (GROUP_OBJ, 0, UNDEFINED),
        (MASK, 1, UNDEFINED),
        (OTHER, 0, UNDEFINED),
    ];
    let mut value = VERSION.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        value.extend_from_slice(&tag.to_le_bytes());
        value.extend_from_slice(&perm.to_le_bytes());
        value.extend_from_slice(&id.to_le_bytes());
    }
    // SAFETY: fd 在调用期间有效，属性名是以 NUL 结尾的字符串，value 在调用期间有效
    let r = unsafe {
        libc::fsetxattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr(), value.as_ptr().cast(), value.len(), 0)
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 所有者的主组，要求是只有他一个人的私有组（组名与用户名相同、没有附加成员）
#[cfg(target_os = "linux")]
fn private_group(uid: u32) -> io::Result<u32> {
    use std::ffi::CStr;

    let refuse = |why: &str| {
        io::Error::other(format!(
            "the file system does not support ACLs and {why}, so the core's controller cannot be protected"
        ))
    };
    let mut buf = vec![0u8; 16 << 10];
    // SAFETY: passwd / group 由 libc 填写，其中的指针指向 buf，在 buf 被释放之前读取
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut result);
        if result.is_null() {
            return Err(refuse(&format!("user {uid} cannot be looked up")));
        }
        let (gid, name) = (pwd.pw_gid, CStr::from_ptr(pwd.pw_name).to_owned());

        let mut grp: libc::group = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr().cast(), buf.len(), &mut result);
        if result.is_null() {
            return Err(refuse(&format!("group {gid} cannot be looked up")));
        }
        let has_members = !grp.gr_mem.is_null() && !(*grp.gr_mem).is_null();
        if CStr::from_ptr(grp.gr_name) != name.as_c_str() || has_members {
            return Err(refuse("the user's primary group is shared with other users"));
        }
        Ok(gid)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn writes_acls() {
        let dir = tempfile::tempdir().unwrap();
        match set_acl(&crate::fsutil::open_dir(dir.path()).unwrap(), 65534) {
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => return,
            result => result.unwrap(),
        }
        // 掩码体现在组权限位上
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o710);
        if let Ok(out) = std::process::Command::new("getfacl").arg("-cn").arg(dir.path()).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
            assert_eq!(lines, ["user::rwx", "user:65534:--x", "group::---", "mask::--x", "other::---"]);
        }
    }

    #[test]
    fn dev_layout_uses_plain_directories() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(dir.path());
        let user = UserId::from_uid(unsafe { libc::geteuid() });
        let addr = prepare(&layout, &user).unwrap();
        assert_eq!(addr, layout.controller(&user));
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(layout.owner_run(&user)).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
