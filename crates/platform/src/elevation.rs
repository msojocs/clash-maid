//! 提权状态与提权运行（docs/07-platform.md §7.2）

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::{fmt, io};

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

/// 提权运行的程序已经退出
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Elevated {
    pub code: i32,
    /// 程序的 stderr。Windows 上经 UAC 启动时拿不到，为空
    pub stderr: String,
}

impl Elevated {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

#[derive(Debug)]
pub enum ElevationError {
    /// 用户取消了 UAC 或认证对话框
    Cancelled,
    /// Linux：没有 polkit 认证代理（或者没有 pkexec），附上可复制的 sudo 命令
    NoAgent {
        command: String,
    },
    Failed(io::Error),
}

impl fmt::Display for ElevationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("the authorization was cancelled"),
            Self::NoAgent { .. } => f.write_str("no authentication agent is available"),
            Self::Failed(e) => write!(f, "cannot run the program as administrator: {e}"),
        }
    }
}

impl std::error::Error for ElevationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed(e) => Some(e),
            _ => None,
        }
    }
}

/// 以 root / 管理员身份运行 `program` 并等它退出。本进程已经提权时直接运行。
///
/// 程序本身的退出码原样返回，由调用方判断；只有取消、无法认证和启动失败才是错误。
pub async fn run_elevated(program: &Path, args: &[OsString]) -> Result<Elevated, ElevationError> {
    if is_elevated() {
        let mut cmd = tokio::process::Command::new(program);
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.args(args);
        return finished(program, &mut cmd).await;
    }
    run_as_admin(program, args).await
}

async fn finished(program: &Path, cmd: &mut tokio::process::Command) -> Result<Elevated, ElevationError> {
    let output = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().await;
    let output = output.map_err(|e| {
        ElevationError::Failed(io::Error::new(e.kind(), format!("cannot run {}: {e}", program.display())))
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    match output.status.code() {
        Some(code) => Ok(Elevated { code, stderr }),
        None => Err(ElevationError::Failed(io::Error::other(format!(
            "{} terminated: {}",
            program.display(),
            output.status
        )))),
    }
}

/// pkexec：126 是用户关闭了认证对话框，127 是未授权、认证失败或没有认证代理
#[cfg(target_os = "linux")]
async fn run_as_admin(program: &Path, args: &[OsString]) -> Result<Elevated, ElevationError> {
    // pkexec 要求绝对路径
    let program = std::path::absolute(program).map_err(ElevationError::Failed)?;
    let no_agent = || ElevationError::NoAgent { command: sudo_command(&program, args) };
    let Some(pkexec) = crate::cmd::find("pkexec") else {
        return Err(no_agent());
    };
    let mut cmd = tokio::process::Command::new(pkexec);
    cmd.arg(&program).args(args);
    let exit = finished(&program, &mut cmd).await?;
    match exit.code {
        126 => Err(ElevationError::Cancelled),
        127 if exit.stderr.contains("No authentication agent") => Err(no_agent()),
        127 => {
            let message = if exit.stderr.is_empty() { "not authorized".to_owned() } else { exit.stderr };
            Err(ElevationError::Failed(io::Error::new(io::ErrorKind::PermissionDenied, message)))
        }
        _ => Ok(exit),
    }
}

/// macOS：通过 AppleScript 的 `do shell script ... with administrator privileges` 弹出系统认证框
#[cfg(target_os = "macos")]
async fn run_as_admin(program: &Path, args: &[OsString]) -> Result<Elevated, ElevationError> {
    let program = std::path::absolute(program).map_err(ElevationError::Failed)?;
    let script = applescript_command(&program, args);
    let mut cmd = tokio::process::Command::new("/usr/bin/osascript");
    cmd.args(["-e", script.as_str()]);
    let exit = finished(&program, &mut cmd).await?;
    if exit.success() {
        return Ok(exit);
    }
    classify_osascript_error(&exit.stderr, || sudo_command(&program, args))
}

#[cfg(any(target_os = "macos", test))]
fn applescript_command(program: &Path, args: &[OsString]) -> String {
    let mut shell = String::new();
    for (i, word) in std::iter::once(program.as_os_str()).chain(args.iter().map(OsString::as_os_str)).enumerate() {
        if i > 0 {
            shell.push(' ');
        }
        quote_posix(&word.to_string_lossy(), &mut shell);
    }
    let escaped = shell.replace('\\', "\\\\").replace('"', "\\\"");
    format!("do shell script \"{escaped}\" with administrator privileges")
}

/// 解析 osascript 失败时的 stderr：`-128` 为用户取消，`-1713` 为无交互会话，其余提取子命令退出码
#[cfg(any(target_os = "macos", test))]
fn classify_osascript_error(stderr: &str, manual: impl FnOnce() -> String) -> Result<Elevated, ElevationError> {
    if stderr.contains("(-128)") {
        return Err(ElevationError::Cancelled);
    }
    if stderr.contains("(-1713)") || stderr.contains("no user interaction is allowed") {
        return Err(ElevationError::NoAgent { command: manual() });
    }
    if let Some((prefix, tail)) = stderr.rsplit_once('(')
        && let Some(code_str) = tail.strip_suffix(')')
        && let Ok(code) = code_str.trim().parse::<i32>()
        && code > 0
    {
        let message = prefix.split_once("execution error:").map_or(prefix, |(_, msg)| msg).trim().to_owned();
        return Ok(Elevated { code, stderr: message });
    }
    Ok(Elevated { code: 1, stderr: stderr.to_owned() })
}

/// `ShellExecuteExW("runas")`。拿不到子进程的输出，只有退出码
#[cfg(windows)]
async fn run_as_admin(program: &Path, args: &[OsString]) -> Result<Elevated, ElevationError> {
    let mut params = String::new();
    for arg in args {
        let Some(arg) = arg.to_str() else {
            let e = io::Error::new(io::ErrorKind::InvalidInput, "arguments must be valid Unicode");
            return Err(ElevationError::Failed(e));
        };
        if !params.is_empty() {
            params.push(' ');
        }
        quote_windows(arg, &mut params);
    }
    let program = program.to_owned();
    let run = tokio::task::spawn_blocking(move || shell_runas(&program, &params)).await;
    run.map_err(|e| ElevationError::Failed(io::Error::other(e)))?
}

#[cfg(windows)]
fn shell_runas(program: &Path, params: &str) -> Result<Elevated, ElevationError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    /// ShellExecuteEx 可能经 COM 委托给外壳扩展，调用前要初始化 COM
    struct Com(bool);
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: 与本线程上成功的 CoInitializeEx 配对
                unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
            }
        }
    }

    let wide = |s: &OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let verb = wide(OsStr::new("runas"));
    let file = wide(program.as_os_str());
    let params = wide(OsStr::new(params));
    let flags = (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32;
    // SAFETY: 没有前置条件
    let hr = unsafe { CoInitializeEx(std::ptr::null(), flags) };
    // S_OK 和 S_FALSE 都要配对 CoUninitialize，RPC_E_CHANGED_MODE 不用
    let _com = Com(hr >= 0);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: params.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    // SAFETY: info 引用的字符串在调用期间有效
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(code) if code == ERROR_CANCELLED as i32 => ElevationError::Cancelled,
            _ => ElevationError::Failed(e),
        });
    }
    if info.hProcess.is_null() {
        return Err(ElevationError::Failed(io::Error::other("the elevated process has no handle")));
    }
    // SAFETY: SEE_MASK_NOCLOSEPROCESS 时进程句柄归调用方所有
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    // SAFETY: 句柄有效
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(ElevationError::Failed(io::Error::last_os_error()));
    }
    let mut code = 0u32;
    // SAFETY: 句柄有效，code 是有效的输出指针
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
        return Err(ElevationError::Failed(io::Error::last_os_error()));
    }
    Ok(Elevated { code: code as i32, stderr: String::new() })
}

/// 按 `CommandLineToArgvW` 的规则给一个参数加引号：引号前的反斜杠加倍再转义引号，结尾的反斜杠加倍
#[cfg(any(windows, test))]
fn quote_windows(arg: &str, out: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
}

/// 给用户复制到终端里运行的命令
#[cfg(any(unix, test))]
fn sudo_command(program: &Path, args: &[OsString]) -> String {
    let words = std::iter::once(program.as_os_str()).chain(args.iter().map(OsString::as_os_str));
    let mut command = "sudo".to_owned();
    for word in words {
        command.push(' ');
        quote_posix(&word.to_string_lossy(), &mut command);
    }
    command
}

#[cfg(any(unix, test))]
fn quote_posix(word: &str, out: &mut String) {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        out.push_str(word);
    } else {
        out.push('\'');
        out.push_str(&word.replace('\'', r"'\''"));
        out.push('\'');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(args: &[&str]) -> String {
        let mut out = String::new();
        for arg in args {
            if !out.is_empty() {
                out.push(' ');
            }
            quote_windows(arg, &mut out);
        }
        out
    }

    #[test]
    fn windows_arguments_survive_command_line_parsing() {
        assert_eq!(windows(&["install", "--allow", "S-1-5-21-1-2-3-1001"]), "install --allow S-1-5-21-1-2-3-1001");
        assert_eq!(windows(&[""]), r#""""#);
        assert_eq!(windows(&[r"C:\Program Files\Clash Maid\cores"]), r#""C:\Program Files\Clash Maid\cores""#);
        // 结尾的反斜杠在引号前要加倍
        assert_eq!(windows(&[r"C:\Program Files\"]), r#""C:\Program Files\\""#);
        // 不需要引号时反斜杠照原样
        assert_eq!(windows(&[r"C:\a\b\"]), r"C:\a\b\");
        assert_eq!(windows(&[r#"say "hi""#]), r#""say \"hi\"""#);
        assert_eq!(windows(&[r#"a\"b"#]), r#""a\\\"b""#);
        assert_eq!(windows(&["a\tb"]), "\"a\tb\"");
    }

    #[test]
    fn sudo_command_can_be_pasted_into_a_shell() {
        let args = ["install", "--allow", "1000", "--geo", "/tmp/a b/it's"].map(OsString::from);
        assert_eq!(
            sudo_command(Path::new("/usr/lib/clash-maid/clash-maid-service"), &args),
            r"sudo /usr/lib/clash-maid/clash-maid-service install --allow 1000 --geo '/tmp/a b/it'\''s'"
        );
        assert_eq!(sudo_command(Path::new("/x"), &[OsString::new(), "$HOME;`id`".into()]), "sudo /x '' '$HOME;`id`'");
    }

    #[test]
    fn osascript_escaping_and_errors() {
        let args = ["install", "--allow", "501", "--geo", "/tmp/a \"b\"/c"].map(OsString::from);
        let script = applescript_command(Path::new("/Applications/Clash Maid.app/Contents/MacOS/svc"), &args);
        assert!(script.starts_with("do shell script \""));
        assert!(script.ends_with("\" with administrator privileges"));
        assert!(script.contains("'/Applications/Clash Maid.app/Contents/MacOS/svc'"));
        assert!(script.contains("\\\"b\\\""));

        assert!(matches!(
            classify_osascript_error("execution error: User canceled. (-128)", String::new),
            Err(ElevationError::Cancelled)
        ));
        assert!(matches!(
            classify_osascript_error("execution error: No user interaction allowed. (-1713)", || "sudo x".into()),
            Err(ElevationError::NoAgent { command }) if command == "sudo x"
        ));
        assert_eq!(
            classify_osascript_error("36:90: execution error: error: bad arg (2)", String::new).unwrap(),
            Elevated { code: 2, stderr: "error: bad arg".into() }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_codes_and_stderr_are_reported() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "echo out; echo ' failed ' >&2; exit 3"]);
        let exit = finished(Path::new("sh"), &mut cmd).await.unwrap();
        assert_eq!(exit, Elevated { code: 3, stderr: "failed".into() });
        assert!(!exit.success());

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "kill -9 $$"]);
        assert!(matches!(finished(Path::new("sh"), &mut cmd).await, Err(ElevationError::Failed(_))));
    }
}
