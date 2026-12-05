//! Sidecar 模式的内核子进程（docs/02-core.md §4–5）。

use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, oneshot, watch};

use super::output::CoreOutput;
use crate::controller::Controller;
use crate::error::{CoreError, ErrorKind, Result};

/// Linux 上 SIGTERM 之后等待 mihomo 清理 auto-route 规则的时间
#[cfg(unix)]
const GRACEFUL_STOP: Duration = Duration::from_secs(3);
/// 强制结束之后等待退出的时间
const KILL_WAIT: Duration = Duration::from_secs(2);

pub struct SidecarSpec<'a> {
    pub binary: PathBuf,
    /// `-d`：工作目录
    pub home: PathBuf,
    /// `-f`：运行时配置
    pub config: PathBuf,
    pub controller: &'a Controller,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitInfo {
    /// 由 [`Sidecar::stop`]（或 drop）请求的退出
    pub requested: bool,
    pub description: String,
}

/// 一个运行中的内核进程。drop 时会停止进程（在后台完成）。
pub struct Sidecar {
    pid: Option<u32>,
    stop: Option<oneshot::Sender<()>>,
    exit: watch::Receiver<Option<ExitInfo>>,
    ready: Arc<Notify>,
}

impl Sidecar {
    /// 必须在 tokio 工作线程上调用（见 `cm_platform::process::harden_sidecar`）
    pub async fn spawn(spec: SidecarSpec<'_>, output: Arc<CoreOutput>) -> Result<Self> {
        let mut cmd = Command::new(&spec.binary);
        cmd.arg("-d")
            .arg(&spec.home)
            .arg("-f")
            .arg(&spec.config)
            .current_dir(&spec.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 兜底：监视任务异常结束时也不留下进程
            .kill_on_drop(true);
        spec.controller.configure(&mut cmd);
        cm_platform::process::harden_sidecar(&mut cmd);

        let mut child = cm_platform::process::spawn(&mut cmd).await.map_err(|e| {
            CoreError::with_source(
                ErrorKind::CoreStartFailed,
                format!("cannot start {}: {e}", spec.binary.display()),
                e,
            )
        })?;
        #[cfg(windows)]
        if let Err(e) = cm_platform::process::assign_to_kill_on_exit_job(&child) {
            tracing::warn!("cannot assign the core to a job object: {e}");
        }
        let pid = child.id();
        tracing::info!(pid, binary = %spec.binary.display(), "core started");

        let ready = Arc::new(Notify::new());
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(pump(stdout, output.clone(), ready.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(pump(stderr, output, ready.clone()));
        }

        let (stop_tx, stop_rx) = oneshot::channel();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let info = monitor(child, stop_rx).await;
            tracing::info!(pid, requested = info.requested, "core exited: {}", info.description);
            exit_tx.send_replace(Some(info));
        });
        Ok(Self { pid, stop: Some(stop_tx), exit: exit_rx, ready })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// 输出中出现 “RESTful API … listening at” 时触发（只触发一次，之后 await 立即返回）
    pub fn ready(&self) -> Arc<Notify> {
        self.ready.clone()
    }

    pub fn has_exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    /// 等待进程退出（意外退出或被停止）
    pub async fn exited(&mut self) -> ExitInfo {
        match self.exit.wait_for(Option::is_some).await {
            Ok(info) => info.clone().expect("checked by wait_for"),
            // 监视任务没有发送就结束了：只可能是运行时正在关闭
            Err(_) => ExitInfo { requested: true, description: "monitor task ended".into() },
        }
    }

    /// 停止进程并等待退出（Linux 先 SIGTERM，3 秒后强制结束）
    pub async fn stop(mut self) -> ExitInfo {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.exited().await
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        // 发送停止请求；监视任务在后台完成停止流程
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn pump(stream: impl AsyncRead + Unpin, output: Arc<CoreOutput>, ready: Arc<Notify>) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf).trim_end().to_owned();
        if line.contains("RESTful API") && line.contains("listening at") {
            ready.notify_one();
        }
        output.push(line);
    }
}

async fn monitor(mut child: Child, stop: oneshot::Receiver<()>) -> ExitInfo {
    tokio::select! {
        status = child.wait() => ExitInfo { requested: false, description: describe(status) },
        // 收到停止请求，或者 Sidecar 被 drop
        _ = stop => {
            let status = terminate(&mut child).await;
            ExitInfo { requested: true, description: describe(status) }
        }
    }
}

async fn terminate(child: &mut Child) -> std::io::Result<ExitStatus> {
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
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the core did not exit after being killed")),
    }
}

fn describe(status: std::io::Result<ExitStatus>) -> String {
    match status {
        Ok(status) => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if let Some(signal) = status.signal() {
                    return format!("killed by signal {signal}");
                }
            }
            match status.code() {
                Some(code) => format!("exit code {code}"),
                None => status.to_string(),
            }
        }
        Err(e) => format!("unknown exit status: {e}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use cm_config::AppPaths;

    use super::*;

    fn fake_core(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("fake-mihomo");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn spec<'a>(binary: PathBuf, dir: &std::path::Path, controller: &'a Controller) -> SidecarSpec<'a> {
        SidecarSpec { binary, home: dir.to_owned(), config: dir.join("config.yaml"), controller }
    }

    #[tokio::test]
    async fn ready_and_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let controller = Controller::for_paths(&AppPaths::at(tmp.path())).unwrap();
        // 收到 SIGTERM 时打印一行再退出
        let binary = fake_core(
            tmp.path(),
            "trap 'echo bye; exit 0' TERM\necho 'level=info msg=\"RESTful API unix listening at: x\"'\n\
             while true; do sleep 0.05; done",
        );
        let output = CoreOutput::new(None);
        let sidecar = Sidecar::spawn(spec(binary, tmp.path(), &controller), output.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), sidecar.ready().notified()).await.unwrap();
        assert!(!sidecar.has_exited());
        let info = sidecar.stop().await;
        assert!(info.requested);
        assert_eq!(info.description, "exit code 0");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(output.tail().iter().any(|l| l == "bye"), "{:?}", output.tail());
    }

    #[tokio::test]
    async fn unexpected_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let controller = Controller::for_paths(&AppPaths::at(tmp.path())).unwrap();
        let binary = fake_core(tmp.path(), "echo \"$@\"\nexit 3");
        let output = CoreOutput::new(None);
        let mut sidecar = Sidecar::spawn(spec(binary, tmp.path(), &controller), output.clone()).await.unwrap();
        let info = tokio::time::timeout(Duration::from_secs(5), sidecar.exited()).await.unwrap();
        assert_eq!(info, ExitInfo { requested: false, description: "exit code 3".into() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let args = &output.tail()[0];
        assert!(args.starts_with("-d ") && args.contains(" -ext-ctl-unix "), "{args}");
    }
}
