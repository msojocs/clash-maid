//! 服务的目录与入口（docs/03-service.md §3）。`--root <dir>` 把所有目录放到一个普通目录下，
//! 供开发时以普通用户身份运行和测试；这时服务没有任何特权，不影响安全性。

use std::path::{Path, PathBuf};

use cg_service_ipc::ControllerAddr;

use crate::users::UserId;

pub const SERVICE_NAME: &str = "clash-gpui-service";
// install 接入之前还没有调用方
#[allow(dead_code)]
pub const BINARY_NAME: &str = if cfg!(windows) { "clash-gpui-service.exe" } else { "clash-gpui-service" };

#[derive(Clone, Debug)]
pub struct Layout {
    /// 状态目录：授权名单、所有者工作目录、geo 数据
    pub state: PathBuf,
    /// 可信内核目录
    pub cores: PathBuf,
    /// IPC socket 与各所有者的控制器 socket
    #[cfg(unix)]
    pub run: PathBuf,
    pub logs: PathBuf,
    pub endpoint: String,
    /// 开发模式（`--root`）：不检查目录的所有者，不设置 ACL
    pub dev: bool,
}

impl Layout {
    #[cfg(unix)]
    pub fn system() -> Self {
        let state = PathBuf::from("/var/lib").join(SERVICE_NAME);
        Self {
            cores: state.join("cores"),
            state,
            run: PathBuf::from("/run").join(SERVICE_NAME),
            logs: PathBuf::from("/var/log").join(SERVICE_NAME),
            endpoint: cg_service_ipc::client::DEFAULT_ENDPOINT.to_owned(),
            dev: false,
        }
    }

    #[cfg(windows)]
    pub fn system() -> Self {
        let state = known_dir("ProgramData", r"C:\ProgramData").join(SERVICE_NAME);
        Self {
            cores: program_dir().join("cores"),
            logs: state.join("logs"),
            state,
            endpoint: cg_service_ipc::client::DEFAULT_ENDPOINT.to_owned(),
            dev: false,
        }
    }

    #[cfg(unix)]
    pub fn dev(root: &Path) -> Self {
        let run = root.join("run");
        Self {
            state: root.join("state"),
            cores: root.join("cores"),
            endpoint: run.join("service.sock").to_string_lossy().into_owned(),
            run,
            logs: root.join("logs"),
            dev: true,
        }
    }

    #[cfg(windows)]
    pub fn dev(root: &Path) -> Self {
        Self {
            state: root.join("state"),
            cores: root.join("cores"),
            logs: root.join("logs"),
            endpoint: format!(r"\\.\pipe\{SERVICE_NAME}-dev-{}", short_hash(root.to_string_lossy().as_bytes())),
            dev: true,
        }
    }

    pub fn manifest(&self) -> PathBuf {
        self.cores.join("manifest.json")
    }

    pub fn allowed_users(&self) -> PathBuf {
        self.state.join("allowed-users.json")
    }

    /// 安装时复制的内置 geo 数据，新所有者的工作目录从这里复制一份
    pub fn geo(&self) -> PathBuf {
        self.state.join("geo")
    }

    /// 所有者的 mihomo 工作目录（`-d`）
    pub fn owner_home(&self, user: &UserId) -> PathBuf {
        self.state.join("owners").join(user.as_str())
    }

    /// 放控制器 socket 的目录，只有所有者能进入（§5）
    #[cfg(unix)]
    pub fn owner_run(&self, user: &UserId) -> PathBuf {
        self.run.join("owners").join(user.as_str())
    }

    pub fn controller(&self, user: &UserId) -> ControllerAddr {
        #[cfg(unix)]
        {
            ControllerAddr::Unix(self.owner_run(user).join("mihomo.sock").to_string_lossy().into_owned())
        }
        #[cfg(windows)]
        {
            let dev = if self.dev { "dev-" } else { "" };
            ControllerAddr::Pipe(format!(
                r"\\.\pipe\clash-gpui-svc-mihomo-{dev}{}",
                short_hash(user.as_str().as_bytes())
            ))
        }
    }
}

/// 服务二进制和可信内核所在的受保护目录
#[cfg(windows)]
pub fn program_dir() -> PathBuf {
    known_dir("ProgramFiles", r"C:\Program Files").join(SERVICE_NAME)
}

#[cfg(windows)]
fn known_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(fallback))
}

/// sha256 的前 8 位十六进制
#[cfg(any(windows, test))]
pub fn short_hash(data: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    hex::encode(&Sha256::digest(data)[..4])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn dev_layout_stays_under_root() {
        let layout = Layout::dev(Path::new("/tmp/x"));
        let user = UserId::parse("1000").unwrap();
        for path in [&layout.state, &layout.cores, &layout.run, &layout.logs, &layout.owner_home(&user)] {
            assert!(path.starts_with("/tmp/x"), "{}", path.display());
        }
        assert_eq!(layout.controller(&user), ControllerAddr::Unix("/tmp/x/run/owners/1000/mihomo.sock".into()));
    }

    #[test]
    fn hashes_briefly() {
        assert_eq!(short_hash(b"abc"), "ba7816bf");
    }
}
