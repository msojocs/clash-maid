//! 内核子进程（docs/03-service.md §8 CoreSupervisor 的进程部分）：收紧环境与权限、输出写入日志、
//! 启动后等到控制器可以连接、停止时先 SIGTERM 再强制结束。

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use cg_service_ipc::ControllerAddr;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

use crate::logs::CoreLogs;
use crate::users::UserId;

/// 等控制器可以连接的时间；之后由客户端通过控制器确认配置已经加载
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL: Duration = Duration::from_millis(100);
/// Linux 上 SIGTERM 之后等待 mihomo 清理 auto-route 规则的时间
#[cfg(unix)]
const GRACEFUL_STOP: Duration = Duration::from_secs(3);
/// 强制结束之后等待退出的时间
const KILL_WAIT: Duration = Duration::from_secs(2);

pub struct Spec<'a> {
    pub binary: &'a Path,
    /// `-d`：所有者工作目录
    pub home: &'a Path,
    pub config: &'a Path,
    pub controller: &'a ControllerAddr,
    pub owner: &'a UserId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    /// 由 [`CoreProcess::stop`]（或 drop）请求的退出
    pub requested: bool,
    pub code: Option<i32>,
    pub description: String,
}

/// 一个运行中的内核进程。drop 时会停止进程（在后台完成）
pub struct CoreProcess {
    pid: u32,
    stop: Option<oneshot::Sender<()>>,
    exit: watch::Receiver<Option<Exit>>,
}

impl CoreProcess {
    /// 必须在 tokio 工作线程上调用（见 [`harden`]）
    pub async fn spawn(spec: &Spec<'_>, logs: &CoreLogs) -> io::Result<Self> {
        let mut cmd = Command::new(spec.binary);
        cmd.arg("-d")
            .arg(spec.home)
            .arg("-f")
            .arg(spec.config)
            .current_dir(spec.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        harden(&mut cmd);
        match spec.controller {
            ControllerAddr::Unix(path) => {
                cmd.arg("-ext-ctl-unix").arg(path);
            }
            ControllerAddr::Pipe(name) => {
                // 管道只允许所有者和 SYSTEM 访问（mihomo 默认允许所有本机用户）
                cmd.arg("-ext-ctl-pipe")
                    .arg(name)
                    .env("LISTEN_NAMEDPIPE_SDDL", format!("D:PAI(A;;GA;;;{})(A;;GA;;;SY)", spec.owner));
                // Windows 也支持 unix socket，而 mihomo 不检查配置里的 external-controller-unix 是否在 SAFE_PATHS 内，
                // 会以 SYSTEM 身份删除并绑定该路径。用参数把它固定在工作目录里（docs/03-service.md §4 第 6 条）
                cmd.arg("-ext-ctl-unix").arg(spec.home.join("unused-controller.sock"));
            }
        }

        let mut child = spawn(&mut cmd).await?;
        #[cfg(windows)]
        let job = match kill_on_close_job(&child) {
            Ok(job) => Some(job),
            Err(e) => {
                tracing::warn!("cannot assign the core to a job object: {e}");
                None
            }
        };
        let pid = child.id().unwrap_or_default();
        tracing::info!(pid, owner = %spec.owner, binary = %spec.binary.display(), "core started");
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(pump(stdout, logs.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(pump(stderr, logs.clone()));
        }

        let (stop_tx, stop_rx) = oneshot::channel();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let exit = monitor(child, stop_rx).await;
            // 关闭作业句柄，同时结束内核留下的子进程（例如 POST /restart 启动的新进程）
            #[cfg(windows)]
            drop(job);
            tracing::info!(pid, requested = exit.requested, "core exited: {}", exit.description);
            exit_tx.send_replace(Some(exit));
        });
        Ok(Self { pid, stop: Some(stop_tx), exit: exit_rx })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 等控制器可以连接；进程提前退出或超时返回原因
    pub async fn wait_ready(&mut self, controller: &ControllerAddr) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        loop {
            if probe(controller).await {
                return Ok(());
            }
            tokio::select! {
                exit = self.exited() => return Err(format!("the core exited during startup ({})", exit.description)),
                () = tokio::time::sleep_until(deadline) => {
                    return Err(format!("the controller did not come up within {} seconds", READY_TIMEOUT.as_secs()));
                }
                () = tokio::time::sleep(READY_POLL) => {}
            }
        }
    }

    /// 等待进程退出（意外退出或被停止）
    pub async fn exited(&mut self) -> Exit {
        wait_exit(&mut self.exit).await
    }

    /// 进程退出时完成；不借用 self，可以交给别的任务等待
    pub fn exit_signal(&self) -> impl Future<Output = Exit> + Send + 'static {
        let mut exit = self.exit.clone();
        async move { wait_exit(&mut exit).await }
    }

    /// 停止进程并等待退出
    pub async fn stop(mut self) -> Exit {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.exited().await
    }
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn wait_exit(exit: &mut watch::Receiver<Option<Exit>>) -> Exit {
    match exit.wait_for(Option::is_some).await {
        Ok(exit) => exit.clone().expect("checked by wait_for"),
        // 监视任务没有发送就结束了：只可能是运行时正在关闭
        Err(_) => Exit { requested: true, code: None, description: "monitor task ended".into() },
    }
}

/// 在 spawn 之前调用。
///
/// - 清空环境变量，只保留运行所需的最少部分；`SAFE_PATHS` 因此不存在，配置只能引用工作目录内的文件（§4 第 3 条）。
/// - Linux：umask 077、新会话、`PR_SET_PDEATHSIG`（服务意外退出时内核随之结束）。PDEATHSIG 绑定的是
///   调用 fork 的线程，必须在 tokio 工作线程上 spawn，不能在 `spawn_blocking` 的线程上。
/// - Windows：`CREATE_NO_WINDOW`；spawn 之后还要放进 [`kill_on_close_job`] 的作业对象。
pub fn harden(cmd: &mut Command) {
    cmd.env_clear();
    #[cfg(unix)]
    {
        cmd.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        #[cfg(target_os = "linux")]
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: 闭包在 fork 之后、exec 之前运行，只调用 async-signal-safe 的函数，不分配内存
        unsafe {
            cmd.pre_exec(move || {
                libc::umask(0o077);
                libc::setsid();
                #[cfg(target_os = "linux")]
                {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // 父进程在 prctl 生效之前就已经退出
                    if libc::getppid() != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        for var in ["SystemRoot", "SystemDrive", "windir", "TEMP", "TMP", "ProgramData", "ComSpec", "PATHEXT"] {
            if let Some(value) = std::env::var_os(var) {
                cmd.env(var, value);
            }
        }
        if let Some(root) = std::env::var_os("SystemRoot") {
            let root = Path::new(&root);
            let path = std::env::join_paths([root.join("System32"), root.to_owned(), root.join(r"System32\Wbem")]);
            if let Ok(path) = path {
                cmd.env("PATH", path);
            }
        }
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// `Command::spawn`，在 Linux 上遇到 `ETXTBSY` 时短暂重试：刚写完的可执行文件可能因为别的线程恰好
/// fork 出的子进程在 exec 之前还持有写句柄而暂时无法执行
pub async fn spawn(cmd: &mut Command) -> io::Result<Child> {
    #[cfg(unix)]
    {
        let mut delay = Duration::from_millis(10);
        for _ in 0..5 {
            match cmd.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                result => return result,
            }
        }
    }
    cmd.spawn()
}

/// 设置了 `KILL_ON_JOB_CLOSE` 的作业对象，每个内核一个。句柄关闭时（内核退出后，或者服务进程退出时由系统关闭）
/// 作业里剩下的进程都会被结束
#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: 作业句柄是内核对象句柄，可以在线程间转移
#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: 由 CreateJobObjectW 创建，只在这里关闭
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// 把子进程放进新的作业对象
#[cfg(windows)]
fn kill_on_close_job(child: &Child) -> io::Result<Job> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    // SAFETY: 参数为空表示默认安全属性、匿名作业
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = Job(handle);
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: info 的类型与信息类别相符，长度正确
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let process = child.raw_handle().ok_or_else(|| io::Error::other("the child process has already exited"))?;
    // SAFETY: 两个句柄都有效
    if unsafe { AssignProcessToJobObject(job.0, process) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

async fn probe(controller: &ControllerAddr) -> bool {
    match controller {
        #[cfg(unix)]
        ControllerAddr::Unix(path) => tokio::net::UnixStream::connect(path).await.is_ok(),
        #[cfg(windows)]
        ControllerAddr::Pipe(name) => {
            const ERROR_PIPE_BUSY: i32 = 231;
            match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                Ok(_) => true,
                Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
            }
        }
        _ => false,
    }
}

async fn pump(stream: impl AsyncRead + Unpin, logs: CoreLogs) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => logs.push(&String::from_utf8_lossy(&buf)),
        }
    }
}

async fn monitor(mut child: Child, stop: oneshot::Receiver<()>) -> Exit {
    tokio::select! {
        status = child.wait() => describe(false, status),
        // 收到停止请求，或者 CoreProcess 被 drop
        _ = stop => {
            let status = terminate(&mut child).await;
            describe(true, status)
        }
    }
}

async fn terminate(child: &mut Child) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: pid 是尚未被回收的子进程，不会指向别的进程
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if let Ok(status) = tokio::time::timeout(GRACEFUL_STOP, child.wait()).await {
            return status;
        }
        tracing::warn!(pid, "core did not exit after SIGTERM, killing it");
    }
    // Windows：TerminateProcess，wintun 适配器随句柄关闭而销毁
    let _ = child.start_kill();
    match tokio::time::timeout(KILL_WAIT, child.wait()).await {
        Ok(status) => status,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "the core did not exit after being killed")),
    }
}

fn describe(requested: bool, status: io::Result<ExitStatus>) -> Exit {
    let (code, description) = match status {
        Ok(status) => {
            #[cfg(unix)]
            let signal = std::os::unix::process::ExitStatusExt::signal(&status);
            #[cfg(not(unix))]
            let signal: Option<i32> = None;
            match (status.code(), signal) {
                (_, Some(signal)) => (None, format!("killed by signal {signal}")),
                (Some(code), _) => (Some(code), format!("exit code {code}")),
                (None, None) => (None, status.to_string()),
            }
        }
        Err(e) => (None, format!("unknown exit status: {e}")),
    };
    Exit { requested, code, description }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use super::*;

    /// 用 shell 脚本模拟内核；脚本不能监听 socket，控制器由测试代为创建
    fn fake_core(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("mihomo");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn owner() -> UserId {
        UserId::from_uid(1000)
    }

    #[tokio::test]
    async fn starts_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        // 打印参数和环境，收到 SIGTERM 时打印一行再退出
        let binary = fake_core(
            dir.path(),
            "echo \"args $*\"; echo \"safe=${SAFE_PATHS-unset} home=${HOME-unset}\"; echo \"umask $(umask)\"\n\
             trap 'echo bye; exit 0' TERM\nwhile :; do sleep 0.05; done",
        );
        let sock = dir.path().join("ctl.sock");
        let controller = ControllerAddr::Unix(sock.to_string_lossy().into_owned());
        let logs = CoreLogs::default();
        let spec = Spec {
            binary: &binary,
            home: dir.path(),
            config: &dir.path().join("config.yaml"),
            controller: &controller,
            owner: &owner(),
        };
        let mut core = CoreProcess::spawn(&spec, &logs).await.unwrap();
        assert!(core.pid() > 0);

        // 控制器出现之前一直等待
        let listener = {
            let sock = sock.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                tokio::net::UnixListener::bind(sock).unwrap()
            })
        };
        let started = tokio::time::Instant::now();
        core.wait_ready(&controller).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        let _listener = listener.await.unwrap();

        let exit = core.stop().await;
        assert_eq!(exit, Exit { requested: true, code: Some(0), description: "exit code 0".into() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let lines = logs.tail(10);
        let home = dir.path().display();
        assert_eq!(lines[0], format!("args -d {home} -f {home}/config.yaml -ext-ctl-unix {}", sock.display()));
        assert_eq!(lines[1..], ["safe=unset home=unset", "umask 0077", "bye"]);
    }

    #[tokio::test]
    async fn reports_early_exits() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_core(dir.path(), "echo 'level=fatal msg=\"broken\"' >&2; exit 3");
        let controller = ControllerAddr::Unix(dir.path().join("ctl.sock").to_string_lossy().into_owned());
        let logs = CoreLogs::default();
        let spec = Spec {
            binary: &binary,
            home: dir.path(),
            config: &dir.path().join("config.yaml"),
            controller: &controller,
            owner: &owner(),
        };
        let mut core = CoreProcess::spawn(&spec, &logs).await.unwrap();
        let e = core.wait_ready(&controller).await.unwrap_err();
        assert_eq!(e, "the core exited during startup (exit code 3)");
        assert_eq!(core.exited().await.code, Some(3));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(logs.tail(1), ["level=fatal msg=\"broken\""]);
    }

    #[tokio::test]
    async fn kills_stubborn_cores() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_core(dir.path(), "trap '' TERM\nwhile :; do sleep 0.05; done");
        let controller = ControllerAddr::Unix(dir.path().join("ctl.sock").to_string_lossy().into_owned());
        let spec = Spec {
            binary: &binary,
            home: dir.path(),
            config: &dir.path().join("config.yaml"),
            controller: &controller,
            owner: &owner(),
        };
        let core = CoreProcess::spawn(&spec, &CoreLogs::default()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let exit = core.stop().await;
        assert_eq!((exit.requested, exit.code, exit.description.as_str()), (true, None, "killed by signal 9"));
    }
}
