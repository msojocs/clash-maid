//! 数据目录的定位与布局（docs/04-config.md §1–2）。

use std::env;
use std::io;
use std::path::{Path, PathBuf};

use crate::fs::create_private_dir;

/// 覆盖数据目录，供开发和测试使用
pub const DATA_DIR_ENV: &str = "CLASH_MAID_DATA_DIR";
/// 可执行文件旁存在这个文件时进入便携模式
pub const PORTABLE_MARKER: &str = ".portable";

/// 开发构建与正式版分开，避免互相干扰
const APP_DIR: &str = if cfg!(debug_assertions) { "clash-maid-dev" } else { "clash-maid" };

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    data: PathBuf,
    runtime: PathBuf,
    portable: bool,
}

impl AppPaths {
    /// 按 环境变量 → 便携模式 → 系统数据目录 的顺序决定数据目录
    pub fn resolve() -> io::Result<Self> {
        if let Some(dir) = env::var_os(DATA_DIR_ENV).filter(|d| !d.is_empty()) {
            let data = PathBuf::from(dir);
            let runtime = data.join("run");
            return Ok(Self { data, runtime, portable: false });
        }
        if let Some(data) = portable_data_dir() {
            let runtime = data.join("run");
            return Ok(Self { data, runtime, portable: true });
        }
        let base = dirs::data_dir()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cannot determine the user data directory"))?;
        let data = base.join(APP_DIR);
        // socket 路径受 sun_path 的 108 字节限制，优先放在 XDG_RUNTIME_DIR 下
        let runtime = dirs::runtime_dir().map(|d| d.join(APP_DIR)).unwrap_or_else(|| data.join("run"));
        Ok(Self { data, runtime, portable: false })
    }

    /// 使用指定的数据目录，运行期目录放在 `<data>/run`
    pub fn at(data: impl Into<PathBuf>) -> Self {
        let data = data.into();
        let runtime = data.join("run");
        Self { data, runtime, portable: false }
    }

    /// 创建数据目录及子目录，Unix 上权限为 0700
    pub fn ensure(&self) -> io::Result<()> {
        for dir in [
            &self.data,
            &self.runtime,
            &self.profiles_dir(),
            &self.mihomo_home(),
            &self.cores_dir(),
            &self.icons_dir(),
            &self.themes_dir(),
            &self.logs_dir(),
            &self.backups_dir(),
        ] {
            create_private_dir(dir)?;
        }
        Ok(())
    }

    pub fn is_portable(&self) -> bool {
        self.portable
    }

    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    /// socket、单实例锁等运行期文件
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    pub fn settings_file(&self) -> PathBuf {
        self.data.join("settings.yaml")
    }

    pub fn clash_base_file(&self) -> PathBuf {
        self.data.join("clash-base.yaml")
    }

    pub fn dns_file(&self) -> PathBuf {
        self.data.join("dns.yaml")
    }

    pub fn profiles_file(&self) -> PathBuf {
        self.data.join("profiles.yaml")
    }

    pub fn state_file(&self) -> PathBuf {
        self.data.join("state.yaml")
    }

    pub fn profiles_dir(&self) -> PathBuf {
        self.data.join("profiles")
    }

    /// 订阅或增强项的文件，`file` 取自 `ProfileItem::file`
    pub fn profile_file(&self, file: &str) -> PathBuf {
        self.profiles_dir().join(file)
    }

    /// Sidecar 模式下内核的工作目录（`-d`）
    pub fn mihomo_home(&self) -> PathBuf {
        self.data.join("mihomo")
    }

    pub fn runtime_config_file(&self) -> PathBuf {
        self.mihomo_home().join("config.yaml")
    }

    pub fn check_config_file(&self) -> PathBuf {
        self.mihomo_home().join("check.yaml")
    }

    pub fn cores_dir(&self) -> PathBuf {
        self.data.join("cores")
    }

    pub fn icons_dir(&self) -> PathBuf {
        self.data.join("icons")
    }

    /// 自定义主题，GPUI Kit 的主题 JSON
    pub fn themes_dir(&self) -> PathBuf {
        self.data.join("themes")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data.join("logs")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data.join("backups")
    }

    /// 应用更新下载目录，存放已下载的安装包与临时分片
    pub fn updates_dir(&self) -> PathBuf {
        self.data.join("updates")
    }
}

fn portable_data_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let dir = exe.parent()?;
    dir.join(PORTABLE_MARKER).is_file().then(|| dir.join("data"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let paths = AppPaths::at("/d");
        assert_eq!(paths.settings_file(), Path::new("/d/settings.yaml"));
        assert_eq!(paths.profile_file("Rabc.yaml"), Path::new("/d/profiles/Rabc.yaml"));
        assert_eq!(paths.runtime_config_file(), Path::new("/d/mihomo/config.yaml"));
        assert_eq!(paths.runtime_dir(), Path::new("/d/run"));
    }

    #[test]
    fn ensure_creates_tree() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::at(dir.path().join("data"));
        paths.ensure().unwrap();
        assert!(paths.profiles_dir().is_dir());
        assert!(paths.mihomo_home().is_dir());
        assert!(paths.runtime_dir().is_dir());
    }
}
