//! Windows 安全描述符、提权检查与受保护目录

use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LUID,
    LocalFree, WIN32_ERROR,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACL, AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
    IsWellKnownSid, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_PRIVILEGE_REMOVED, SECURITY_ATTRIBUTES,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// 只有 SYSTEM 和 Administrators 能访问，不继承上级目录的 ACL：
/// ProgramData 默认允许普通用户在子目录里创建文件（docs/03-service.md §3）
const PRIVATE_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

pub struct SecurityDescriptor(pub PSECURITY_DESCRIPTOR);

// SAFETY: 描述符创建后只读，生命周期内不会被释放
unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = null_mut();
        // SAFETY: sddl 以 NUL 结尾；descriptor 由系统分配，drop 时 LocalFree
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配
        unsafe { LocalFree(self.0) };
    }
}

/// 当前进程是否以管理员身份（提权后）运行；LocalSystem 也算
pub fn is_elevated() -> bool {
    // SAFETY: 句柄在本函数内打开和关闭，elevation 的大小与传入的长度一致
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// 从本进程的令牌中永久移除特权（令牌里本来没有的跳过）。之后创建的子进程继承同样的令牌
pub fn remove_privileges(names: &[&str]) -> io::Result<()> {
    let mut token: HANDLE = null_mut();
    // SAFETY: 句柄由 Handle 负责关闭
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Handle(token);
    for name in names {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut luid = LUID { LowPart: 0, HighPart: 0 };
        // SAFETY: name 以 NUL 结尾；privileges 只含一项，与 PrivilegeCount 一致
        unsafe {
            if LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid) == 0 {
                return Err(io::Error::last_os_error());
            }
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_REMOVED }],
            };
            if AdjustTokenPrivileges(token.0, 0, &privileges, 0, null_mut(), null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            // 调用成功时也要看 GetLastError：令牌里没有这个特权时为 ERROR_NOT_ALL_ASSIGNED
            let error = GetLastError();
            if error != 0 && error != ERROR_NOT_ALL_ASSIGNED {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
    }
    Ok(())
}

/// 创建只有 SYSTEM 和 Administrators 能访问的目录（上级目录必须存在）。目录已存在时，
/// 要求它不是重解析点、所有者是 SYSTEM 或 Administrators（防止普通用户抢先创建），再重设 ACL
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let descriptor = SecurityDescriptor::from_sddl(PRIVATE_DIR_SDDL)?;
    let name = wide(path);
    let attributes = descriptor.attributes();
    // SAFETY: name 以 NUL 结尾，attributes 和其中的描述符在调用期间有效
    if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
        return Err(error);
    }
    let dir = Handle::open_dir(&name)?;
    // SAFETY: 句柄有效；GetSecurityInfo 分配的描述符用 LocalFree 释放，owner 指向其中
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(dir.0, &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(io::Error::other(format!("{} is not a plain directory", path.display())));
        }
        let mut owner: PSID = null_mut();
        let mut owner_descriptor: PSECURITY_DESCRIPTOR = null_mut();
        check(GetSecurityInfo(
            dir.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut owner_descriptor,
        ))?;
        let trusted =
            IsWellKnownSid(owner, WinLocalSystemSid) != 0 || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0;
        LocalFree(owner_descriptor);
        if !trusted {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is owned by another user; delete it and try again", path.display()),
            ));
        }
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = null_mut();
        if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) == 0 {
            return Err(io::Error::last_os_error());
        }
        // 可继承的 ACE 会同时应用到已有的子项
        check(SetSecurityInfo(
            dir.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        ))
    }
}

pub fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

struct Handle(HANDLE);

impl Handle {
    /// 打开目录本身（不跟随重解析点），用于读取所有者和修改 ACL
    fn open_dir(name: &[u16]) -> io::Result<Self> {
        // SAFETY: name 以 NUL 结尾
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                READ_CONTROL | WRITE_DAC,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: 由 CreateFileW 打开
        unsafe { CloseHandle(self.0) };
    }
}
