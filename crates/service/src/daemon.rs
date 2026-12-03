//! `run` 命令（docs/03-service.md §2）：启动 IPC 服务和内核监督，收到停止请求后停止内核再退出。
//! Linux 上由 systemd 以 `Type=notify` 启动；Windows 上由服务管理器启动，`--root` 时在控制台运行。

use std::future::Future;
use std::io;

use crate::fsutil;
use crate::layout::Layout;
use crate::logs::CoreLogs;
use crate::server::{self, Listener};
use crate::supervisor::{self, Supervisor};

/// 就绪后调用 `ready`；`stop` 完成后停止内核并返回
pub async fn run(layout: Layout, ready: impl FnOnce(), stop: impl Future<Output = ()>) -> Result<(), String> {
    fsutil::create_private_dir(&layout.state, layout.dev)
        .and_then(|()| fsutil::create_dir(&layout.logs, 0o700))
        .map_err(|e| format!("cannot create the state directories: {e}"))?;
    if let Err(e) = crate::home::prune(&layout) {
        tracing::warn!("cannot remove the files of users who are no longer allowed: {e}");
    }
    let listener = Listener::bind(&layout).map_err(|e| format!("cannot listen on {}: {e}", layout.endpoint))?;
    let logs = CoreLogs::with_file(layout.logs.join("core.log"));
    let supervisor = Supervisor::new(layout.clone(), logs, supervisor::GRACE);
    let server = tokio::spawn(server::serve(listener, supervisor.clone(), layout.clone()));
    tracing::info!(endpoint = %layout.endpoint, dev = layout.dev, version = crate::VERSION, "the service is ready");
    ready();

    stop.await;
    tracing::info!("stopping the service");
    // 先断开所有连接、删除 socket，再停内核
    server.abort();
    let _ = server.await;
    supervisor.shutdown().await;
    tracing::info!("the service stopped");
    Ok(())
}

/// 控制台或 systemd 下就绪
pub fn ready() {
    #[cfg(target_os = "linux")]
    sd_notify("READY=1");
}

/// SIGTERM（systemd 停止服务）或 SIGINT
#[cfg(unix)]
pub fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
        #[cfg(target_os = "linux")]
        sd_notify("STOPPING=1");
    })
}

/// 控制台模式下的 Ctrl+C
#[cfg(windows)]
pub fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
    })
}

/// 向 `$NOTIFY_SOCKET` 发送状态；不是由 systemd 启动时什么也不做
#[cfg(target_os = "linux")]
fn sd_notify(state: &str) {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else { return };
    // 以 @ 开头的是抽象命名空间的地址
    let addr = match path.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name),
        None => SocketAddr::from_pathname(&path),
    };
    let result = addr.and_then(|addr| UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &addr));
    if let Err(e) = result {
        tracing::warn!("cannot notify systemd: {e}");
    }
}

#[cfg(windows)]
pub mod windows {
    use std::ffi::OsString;
    use std::fs::{self, OpenOptions};
    use std::process::ExitCode;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::Notify;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    use crate::layout::{Layout, SERVICE_NAME};

    /// 不是由服务管理器启动时 `StartServiceCtrlDispatcherW` 返回 ERROR_FAILED_SERVICE_CONTROLLER_CONNECT
    const NOT_A_SERVICE: i32 = 1063;
    const MAX_LOG: u64 = 4 << 20;

    define_windows_service!(ffi_service_main, service_main);

    /// 交给服务管理器，直到服务停止
    pub fn dispatch() -> ExitCode {
        match service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
            Ok(()) => ExitCode::SUCCESS,
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(NOT_A_SERVICE) => {
                eprintln!(
                    "error: `run` is meant to be started by the service manager; use `run --root <dir>` in a console"
                );
                ExitCode::from(2)
            }
            Err(e) => {
                eprintln!("error: cannot connect to the service manager: {e}");
                ExitCode::FAILURE
            }
        }
    }

    fn service_main(_arguments: Vec<OsString>) {
        let layout = Layout::system();
        init_log(&layout);
        // 内核继承服务的令牌；mihomo 的 `ntp.write-to-system` 不能让普通用户借服务修改系统时间
        if let Err(e) = crate::winsec::remove_privileges(&["SeSystemtimePrivilege"]) {
            tracing::warn!("cannot remove privileges from the service token: {e}");
        }
        if let Err(e) = run_service(layout) {
            tracing::error!("{e}");
        }
    }

    fn run_service(layout: Layout) -> Result<(), String> {
        let stop = Arc::new(Notify::new());
        let handler = {
            let stop = stop.clone();
            move |control| match control {
                ServiceControl::Stop | ServiceControl::Preshutdown => {
                    stop.notify_one();
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };
        let handle = service_control_handler::register(SERVICE_NAME, handler)
            .map_err(|e| format!("cannot register the control handler: {e}"))?;
        let set = |state, controls_accepted, exit_code| {
            let status = ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted,
                exit_code,
                checkpoint: 0,
                wait_hint: if state == ServiceState::Running { Duration::ZERO } else { Duration::from_secs(15) },
                process_id: None,
            };
            if let Err(e) = handle.set_service_status(status) {
                tracing::warn!("cannot report the service status: {e}");
            }
        };
        let success = ServiceExitCode::Win32(0);
        set(ServiceState::StartPending, ServiceControlAccept::empty(), success);
        let result = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime.block_on(super::run(
                layout,
                || set(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN, success),
                async {
                    stop.notified().await;
                    set(ServiceState::StopPending, ServiceControlAccept::empty(), success);
                },
            )),
            Err(e) => Err(format!("cannot start the runtime: {e}")),
        };
        let exit_code = if result.is_ok() { success } else { ServiceExitCode::ServiceSpecific(1) };
        set(ServiceState::Stopped, ServiceControlAccept::empty(), exit_code);
        result
    }

    /// 服务没有控制台，日志写到 `logs\service.log`，启动时超过上限就轮转一次
    fn init_log(layout: &Layout) {
        let path = layout.logs.join("service.log");
        let dirs = crate::fsutil::create_private_dir(&layout.state, layout.dev)
            .and_then(|()| crate::fsutil::create_dir(&layout.logs, 0o700));
        let file = dirs.and_then(|()| {
            if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
                fs::rename(&path, path.with_extension("log.1"))?;
            }
            OpenOptions::new().create(true).append(true).open(&path)
        });
        let builder = tracing_subscriber::fmt().with_env_filter(crate::log_filter()).with_ansi(false);
        match file {
            Ok(file) => builder.with_writer(Mutex::new(file)).init(),
            Err(_) => builder.with_writer(std::io::sink).init(),
        }
    }
}
