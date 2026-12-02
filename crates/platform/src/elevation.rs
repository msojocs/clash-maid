//! 提权状态（docs/07-platform.md §7.2）

/// 当前进程是否以 root / 管理员（已提升的令牌）运行
#[cfg(unix)]
pub fn is_elevated() -> bool {
    // SAFETY: geteuid 没有前置条件，总是成功
    unsafe { libc::geteuid() == 0 }
}

/// 当前进程是否以 root / 管理员（已提升的令牌）运行
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{TOKEN_ELEVATION, TokenElevation};

    let elevation = crate::win::process_token().and_then(|token| crate::win::token_info(&token, TokenElevation));
    match elevation {
        // SAFETY: 缓冲区由 GetTokenInformation(TokenElevation) 填充，按 8 字节对齐
        Ok(buf) => unsafe { (*buf.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0 },
        Err(e) => {
            tracing::warn!("failed to query token elevation: {e}");
            false
        }
    }
}
