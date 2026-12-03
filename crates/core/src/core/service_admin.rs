//! 在应用里安装、修复、卸载服务（docs/03-service.md §7），以及把升级后的内核交给服务（docs/02-core.md §10）：
//! 以管理员身份运行安装目录中的服务程序。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::{fs, io};

use cg_config::fs::create_private_dir;
use cg_config::settings::CoreChannel;
use cg_platform::elevation::{self, Elevated, ElevationError};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, ErrorKind, Result};
use crate::geo::GEO_FILES;

/// 开发用：服务的所有文件放在这个目录下（服务程序的 `--root`），以普通权限运行，不提权
pub const ROOT_ENV: &str = "CLASH_MASTER_SERVICE_ROOT";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    /// 安装，或者更新已经安装的服务
    Install,
    /// 在同一次提权里卸载再安装，授权名单只剩当前用户
    Repair,
    Uninstall,
}

impl ServiceAction {
    fn verb(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Repair => "repair",
            Self::Uninstall => "uninstall",
        }
    }
}

/// 交给服务的文件。卸载时不用
#[derive(Clone, Debug, Default)]
pub struct ServiceFiles {
    /// 设置中所选通道的内核，服务把它复制进受保护目录作为可信内核
    pub core: Option<(CoreChannel, PathBuf)>,
    /// geo 数据所在的目录，即内核工作目录；只交出认识的文件
    pub geo: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ran {
    Finished,
    /// 没有认证代理：需要用户在终端里运行这条命令，之后再检查服务状态
    Manual(String),
}

#[derive(Clone, Debug)]
pub struct ServiceAdmin {
    /// 安装目录中的服务程序
    pub program: PathBuf,
    /// AppImage：root 读不到当前用户的 FUSE 挂载目录，先把服务程序、内核和 geo 数据复制到这里
    pub staging: Option<PathBuf>,
    /// 见 [`ROOT_ENV`]
    pub root: Option<PathBuf>,
}

/// 准备好的命令行
#[derive(Debug, PartialEq, Eq)]
struct Prepared {
    program: PathBuf,
    args: Vec<OsString>,
}

impl ServiceAdmin {
    /// 运行服务程序并等它退出。用户取消认证时返回 [`ErrorKind::Cancelled`]，
    /// 服务程序报错时返回 [`ErrorKind::Service`]
    pub async fn run(&self, action: ServiceAction, files: ServiceFiles) -> Result<Ran> {
        let user = current_user()?;
        self.execute(action.verb(), move |admin| admin.prepare(action, &files, &user)).await
    }

    /// 把升级后的内核交给服务（`core install`），服务登记为这个通道的可信内核（docs/02-core.md §10）。
    /// 返回值与 [`run`](Self::run) 相同
    pub async fn install_core(&self, channel: CoreChannel, core: PathBuf) -> Result<Ran> {
        self.execute("core install", move |admin| admin.prepare_core(channel, &core)).await
    }

    async fn execute(
        &self,
        what: &'static str,
        prepare: impl FnOnce(&Self) -> Result<Prepared> + Send + 'static,
    ) -> Result<Ran> {
        let admin = self.clone();
        let prepared = tokio::task::spawn_blocking(move || prepare(&admin)).await??;
        tracing::info!(command = what, program = %prepared.program.display(), "running the service program");
        let exit = if self.root.is_some() {
            run_directly(&prepared).await
        } else {
            elevation::run_elevated(&prepared.program, &prepared.args).await
        };
        let ran = match exit {
            Ok(exit) if exit.success() => Ok(Ran::Finished),
            Ok(exit) => Err(CoreError::new(ErrorKind::Service, failure(&exit))),
            Err(ElevationError::Cancelled) => {
                Err(CoreError::new(ErrorKind::Cancelled, "the authorization was cancelled"))
            }
            // 暂存的文件留给手动命令
            Err(ElevationError::NoAgent { command }) => return Ok(Ran::Manual(command)),
            Err(e) => Err(CoreError::with_source(ErrorKind::Service, e.to_string(), e)),
        };
        if let Some(dir) = self.staging.clone() {
            let removed = tokio::task::spawn_blocking(move || fs::remove_dir_all(dir)).await;
            if let Ok(Err(e)) = removed
                && e.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!("cannot remove the staging directory: {e}");
            }
        }
        ran
    }

    fn prepare(&self, action: ServiceAction, files: &ServiceFiles, user: &str) -> Result<Prepared> {
        let (program, mut args) = self.begin()?;
        args.push(action.verb().into());
        if action == ServiceAction::Uninstall {
            return Ok(Prepared { program, args });
        }
        args.extend(["--allow".into(), user.into()]);
        if let Some((channel, core)) = &files.core {
            let (core, sha256) = self.stage_core(core)?;
            args.extend(["--core".into(), core.into(), "--sha256".into(), sha256.into()]);
            args.extend(["--channel".into(), channel_arg(*channel).into()]);
        }
        if let Some(geo) = files.geo.as_deref().filter(|g| g.is_dir()) {
            let geo = self.stage_geo(geo).map_err(|e| io_error("cannot stage the geo data", e))?;
            args.extend(["--geo".into(), geo.into()]);
        }
        Ok(Prepared { program, args })
    }

    fn prepare_core(&self, channel: CoreChannel, core: &Path) -> Result<Prepared> {
        let (program, mut args) = self.begin()?;
        let (core, sha256) = self.stage_core(core)?;
        args.extend(["core".into(), "install".into(), "--channel".into(), channel_arg(channel).into()]);
        args.extend(["--from".into(), core.into(), "--sha256".into(), sha256.into()]);
        Ok(Prepared { program, args })
    }

    /// 清空暂存目录、暂存服务程序，返回程序和子命令之前的参数
    fn begin(&self) -> Result<(PathBuf, Vec<OsString>)> {
        if !self.program.is_file() {
            return Err(CoreError::new(
                ErrorKind::Unsupported,
                format!("the service program {} is missing", self.program.display()),
            ));
        }
        if let Some(dir) = &self.staging {
            // 上次留下的文件（例如用户没有运行的手动命令）
            if let Err(e) = fs::remove_dir_all(dir)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(io_error("cannot clear the staging directory", e));
            }
            create_private_dir(dir).map_err(|e| io_error("cannot create the staging directory", e))?;
        }
        let program = self.stage(&self.program).map_err(|e| io_error("cannot stage the service program", e))?;
        let mut args: Vec<OsString> = Vec::new();
        if let Some(root) = &self.root {
            args.extend(["--root".into(), root.into()]);
        }
        Ok((program, args))
    }

    /// 暂存内核，返回服务程序应该读取的路径和 sha256。hash 算的是暂存后的文件
    fn stage_core(&self, core: &Path) -> Result<(PathBuf, String)> {
        let core = self.stage(core).map_err(|e| io_error("cannot stage the core", e))?;
        let sha256 = sha256_file(&core).map_err(|e| io_error("cannot hash the core", e))?;
        Ok((core, sha256))
    }

    /// 需要时复制到暂存目录，返回服务程序应该读取的路径
    fn stage(&self, file: &Path) -> io::Result<PathBuf> {
        let Some(dir) = &self.staging else { return Ok(file.to_owned()) };
        let name = file.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file"))?;
        let target = dir.join(name);
        // 保留可执行权限
        fs::copy(file, &target)?;
        Ok(target)
    }

    fn stage_geo(&self, geo: &Path) -> io::Result<PathBuf> {
        let Some(dir) = &self.staging else { return Ok(geo.to_owned()) };
        let target = dir.join("geo");
        fs::create_dir(&target)?;
        for name in GEO_FILES.map(|f| f.name) {
            let source = geo.join(name);
            if source.is_file() {
                fs::copy(&source, target.join(name))?;
            }
        }
        Ok(target)
    }
}

fn io_error(what: &str, e: io::Error) -> CoreError {
    CoreError::with_source(ErrorKind::Io, format!("{what}: {e}"), e)
}

fn channel_arg(channel: CoreChannel) -> &'static str {
    match channel {
        CoreChannel::Stable => "stable",
        CoreChannel::Alpha => "alpha",
    }
}

async fn run_directly(prepared: &Prepared) -> std::result::Result<Elevated, ElevationError> {
    let output = tokio::process::Command::new(&prepared.program)
        .args(&prepared.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(ElevationError::Failed)?;
    let code =
        output.status.code().ok_or_else(|| ElevationError::Failed(io::Error::other(output.status.to_string())))?;
    Ok(Elevated { code, stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned() })
}

/// 服务程序把错误写成 `error: …`，参数错误之后还跟着用法说明
fn failure(exit: &Elevated) -> String {
    let message = exit.stderr.lines().find_map(|l| l.strip_prefix("error: ")).or_else(|| exit.stderr.lines().next());
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(message) => format!("the service program failed: {message}"),
        None => format!("the service program exited with code {}", exit.code),
    }
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// 服务授权名单里的用户：Linux 是 uid，Windows 是 SID
#[cfg(unix)]
fn current_user() -> Result<String> {
    // SAFETY: getuid 没有前置条件，总是成功
    Ok(unsafe { libc::getuid() }.to_string())
}

#[cfg(windows)]
fn current_user() -> Result<String> {
    cg_platform::identity::current_user_sid()
        .map_err(|e| CoreError::with_source(ErrorKind::Internal, format!("cannot read the current user: {e}"), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(prepared: &Prepared) -> Vec<String> {
        prepared.args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn install_passes_the_core_and_geo_data() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("clash-master-service");
        fs::write(&program, "service").unwrap();
        let core = dir.path().join("mihomo");
        fs::write(&core, "core").unwrap();
        let geo = dir.path().join("resources");
        fs::create_dir(&geo).unwrap();
        let admin = ServiceAdmin { program: program.clone(), staging: None, root: None };
        let files = ServiceFiles { core: Some((CoreChannel::Alpha, core.clone())), geo: Some(geo.clone()) };

        let prepared = admin.prepare(ServiceAction::Install, &files, "1000").unwrap();
        assert_eq!(prepared.program, program);
        let sha = hex::encode(Sha256::digest(b"core"));
        let core = core.to_string_lossy();
        let geo = geo.to_string_lossy();
        assert_eq!(
            args(&prepared),
            ["install", "--allow", "1000", "--core", &*core, "--sha256", &sha, "--channel", "alpha", "--geo", &*geo]
        );
        let prepared = admin.prepare(ServiceAction::Repair, &ServiceFiles::default(), "1000").unwrap();
        assert_eq!(args(&prepared), ["repair", "--allow", "1000"]);
        // 卸载不需要文件
        let prepared = admin.prepare(ServiceAction::Uninstall, &files, "1000").unwrap();
        assert_eq!(args(&prepared), ["uninstall"]);
        // 开发时的目录在命令之前
        let admin = ServiceAdmin { root: Some(dir.path().join("root")), ..admin };
        let prepared = admin.prepare(ServiceAction::Uninstall, &files, "1000").unwrap();
        assert_eq!(args(&prepared)[2..], ["uninstall"]);
        assert_eq!(prepared.args[..2], [OsString::from("--root"), dir.path().join("root").into_os_string()]);

        // 升级后的内核
        let prepared = admin.prepare_core(CoreChannel::Stable, Path::new(&*core)).unwrap();
        assert_eq!(
            args(&prepared)[2..],
            ["core", "install", "--channel", "stable", "--from", &*core, "--sha256", &sha]
        );
    }

    #[test]
    fn staging_copies_what_the_service_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mount");
        fs::create_dir_all(mount.join("cores")).unwrap();
        fs::create_dir_all(mount.join("resources")).unwrap();
        fs::write(mount.join("clash-master-service"), "service").unwrap();
        fs::write(mount.join("cores/mihomo"), "core").unwrap();
        fs::write(mount.join("resources/Country.mmdb"), "mmdb").unwrap();
        fs::write(mount.join("resources/other.txt"), "x").unwrap();
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("stale"), "x").unwrap();
        let admin =
            ServiceAdmin { program: mount.join("clash-master-service"), staging: Some(staging.clone()), root: None };
        let files = ServiceFiles {
            core: Some((CoreChannel::Stable, mount.join("cores/mihomo"))),
            geo: Some(mount.join("resources")),
        };

        let prepared = admin.prepare(ServiceAction::Install, &files, "1000").unwrap();
        assert_eq!(prepared.program, staging.join("clash-master-service"));
        let args = args(&prepared);
        assert_eq!(args[4], staging.join("mihomo").to_string_lossy());
        assert_eq!(args[10], staging.join("geo").to_string_lossy());
        assert_eq!(fs::read_to_string(staging.join("mihomo")).unwrap(), "core");
        assert_eq!(fs::read_to_string(staging.join("geo/Country.mmdb")).unwrap(), "mmdb");
        assert!(!staging.join("geo/other.txt").exists());
        assert!(!staging.join("stale").exists());

        let prepared = admin.prepare_core(CoreChannel::Alpha, &mount.join("cores/mihomo")).unwrap();
        assert_eq!(prepared.program, staging.join("clash-master-service"));
        assert_eq!(prepared.args[5], staging.join("mihomo"));
        assert!(!staging.join("geo").exists());

        // 没有服务程序：这个构建不能安装服务
        let admin = ServiceAdmin { program: mount.join("missing"), ..admin };
        let e = admin.prepare(ServiceAction::Install, &files, "1000").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
    }

    #[test]
    fn failures_show_the_service_error() {
        let exit = |code, stderr: &str| Elevated { code, stderr: stderr.into() };
        assert_eq!(
            failure(&exit(1, "error: cannot copy the geo data: denied")),
            "the service program failed: cannot copy the geo data: denied"
        );
        let usage = "error: install needs --allow <user>\n\nusage: clash-master-service <command> [options]";
        assert_eq!(failure(&exit(2, usage)), "the service program failed: install needs --allow <user>");
        assert_eq!(failure(&exit(3, "")), "the service program exited with code 3");
        assert_eq!(failure(&exit(1, "panicked")), "the service program failed: panicked");
    }
}
