//! Sidecar 内核进程的加固（docs/02-core.md §5）：不弹控制台窗口，并保证随应用一起退出，
//! 即使应用被强制结束也不会留下孤儿进程继续占用端口。

/// 在 spawn 之前调用。
///
/// - Linux：umask 077（内核写出的 cache.db、socket 只有本用户可访问）、新会话（终端的 Ctrl+C
///   不会直接打断内核，由应用负责停止），以及 `PR_SET_PDEATHSIG`。
///   注意 PDEATHSIG 绑定的是**调用 fork 的线程**：必须在 tokio 工作线程上 spawn，
///   不能在 `spawn_blocking` 的线程上，否则该线程空闲退出时内核会被一并结束。
/// - Windows：`CREATE_NO_WINDOW`。spawn 之后还要调用 [`assign_to_kill_on_exit_job`]。
pub fn harden_sidecar(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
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
                        return Err(std::io::Error::last_os_error());
                    }
                    // 父进程在 prctl 生效之前就已经退出
                    if libc::getppid() != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// `Command::spawn`，在 Linux 上遇到 `ETXTBSY` 时短暂重试。
///
/// 刚写完的可执行文件（例如升级后的内核）可能因为本进程别的线程恰好 fork 出的子进程在 exec 之前
/// 还持有它的写句柄而无法执行，这个窗口很短。
pub async fn spawn(cmd: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    #[cfg(unix)]
    {
        let mut delay = std::time::Duration::from_millis(10);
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

/// 把子进程放进一个设置了 `KILL_ON_JOB_CLOSE` 的作业对象。作业句柄在本进程退出时由系统关闭，
/// 作业中的进程随之被结束。
#[cfg(windows)]
pub fn assign_to_kill_on_exit_job(child: &tokio::process::Child) -> std::io::Result<()> {
    use std::io;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    struct Job(HANDLE);
    // SAFETY: 作业句柄是内核对象句柄，可以在线程间共享；它在进程生命周期内不会被关闭
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    static JOB: OnceLock<Result<Job, i32>> = OnceLock::new();

    let job = JOB.get_or_init(|| {
        let last_error = || io::Error::last_os_error().raw_os_error().unwrap_or_default();
        // SAFETY: 参数为空表示默认安全属性、匿名作业
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(last_error());
        }
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: info 的类型与信息类别相符，长度正确
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let e = last_error();
            // SAFETY: job 是刚创建、尚未共享的句柄
            unsafe { CloseHandle(job) };
            return Err(e);
        }
        Ok(Job(job))
    });
    let job = job.as_ref().map_err(|e| io::Error::from_raw_os_error(*e))?;
    let process = child.raw_handle().ok_or_else(|| io::Error::other("the child process has already exited"))?;
    // SAFETY: 两个句柄都有效
    if unsafe { AssignProcessToJobObject(job.0, process) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
