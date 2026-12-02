//! 当前用户的身份（Windows SID），用于命名管道的名称和 ACL（docs/02-core.md §7.1）

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{TOKEN_USER, TokenUser};

/// 当前进程令牌所属用户的 SID 字符串，如 `S-1-5-21-…-1001`
pub fn current_user_sid() -> io::Result<String> {
    let token = crate::win::process_token()?;
    let buf = crate::win::token_info(&token, TokenUser)?;
    // SAFETY: 缓冲区由 GetTokenInformation(TokenUser) 填充，SID 指向缓冲区内部，buf 在此期间存活
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut wide = ptr::null_mut();
    // SAFETY: sid 有效；成功时 wide 指向由 LocalAlloc 分配、以 0 结尾的字符串
    if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: wide 以 0 结尾，读完后用 LocalFree 释放且不再使用
    unsafe {
        let len = (0..).take_while(|&i| *wide.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(wide, len));
        LocalFree(wide.cast());
        Ok(sid)
    }
}
