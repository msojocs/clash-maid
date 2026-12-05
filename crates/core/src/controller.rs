//! 应用自己连接内核所用的本地控制器（docs/02-core.md §7.1）。
//!
//! mihomo 对 unix socket 和命名管道上的请求不校验 secret，访问控制完全依赖
//! socket 父目录的权限（Linux）或管道的 ACL（Windows）。命名规则见 `cm_platform::ipc`。

use cm_config::AppPaths;
use cm_config::enhance::LocalController;
use cm_mihomo::Endpoint;
use cm_platform::ipc;
use tokio::process::Command;

use crate::error::{CoreError, ErrorKind, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    endpoint: Endpoint,
    local: LocalController,
    #[cfg(windows)]
    sddl: String,
}

impl Controller {
    pub fn for_paths(paths: &AppPaths) -> Result<Self> {
        #[cfg(unix)]
        {
            let path = ipc::socket_path(paths.runtime_dir(), paths.data_dir(), ipc::current_uid(), "mihomo.sock");
            Ok(Self { endpoint: Endpoint::Unix(path.clone()), local: LocalController::Unix(path) })
        }
        #[cfg(windows)]
        {
            let sid = cm_platform::identity::current_user_sid().map_err(|e| {
                CoreError::with_source(ErrorKind::Internal, format!("cannot determine the current user SID: {e}"), e)
            })?;
            let name = ipc::pipe_name("mihomo", &sid, paths.data_dir());
            Ok(Self {
                endpoint: Endpoint::Pipe(name.clone()),
                local: LocalController::Pipe(name),
                sddl: ipc::owner_only_sddl(&sid),
            })
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 写进运行时配置的 `external-controller-unix` / `external-controller-pipe`
    pub fn local(&self) -> &LocalController {
        &self.local
    }

    /// 启动内核前调用：Linux 上创建（或检查）0700 的 socket 目录，删除残留的 socket
    pub fn prepare(&self) -> Result<()> {
        #[cfg(unix)]
        if let LocalController::Unix(path) = &self.local {
            let dir = path.parent().ok_or_else(|| CoreError::internal("socket path has no parent"))?;
            ipc::prepare_socket_dir(dir).map_err(|e| {
                CoreError::with_source(ErrorKind::Io, format!("cannot prepare {}: {e}", dir.display()), e)
            })?;
            cm_config::fs::remove_if_exists(path)?;
        }
        Ok(())
    }

    /// 给内核进程加上控制器参数（以及 Windows 上的管道 ACL）
    pub fn configure(&self, cmd: &mut Command) {
        match &self.local {
            LocalController::Unix(path) => {
                cmd.arg("-ext-ctl-unix").arg(path);
            }
            LocalController::Pipe(name) => {
                cmd.arg("-ext-ctl-pipe").arg(name);
            }
        }
        #[cfg(windows)]
        cmd.env("LISTEN_NAMEDPIPE_SDDL", &self.sddl);
    }
}
