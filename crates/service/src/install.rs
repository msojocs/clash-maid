//! `install` / `uninstall`（docs/03-service.md §7）：把服务二进制和内核放到普通用户不能改写的位置，
//! 登记授权用户，再交给 systemd / 服务管理器。可以重复执行：替换文件、保留授权名单、重启服务。
//! `--root` 时文件都放在 root 下，只打印本应执行的系统操作。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cli::CoreSource;
use crate::fsutil;
use crate::home::GEO_FILES;
use crate::layout::{BINARY_NAME, Layout};
use crate::manifest;
use crate::users::{AllowedUsers, UserId};

#[cfg(target_os = "macos")]
pub use launchd::{Target, install, uninstall};
#[cfg(windows)]
pub use scm::{Target, install, uninstall};
#[cfg(target_os = "linux")]
pub use systemd::{Target, install, uninstall};

/// geo 数据中最大的 GeoSite.dat 目前约 10 MiB
const MAX_GEO_FILE: u64 = 256 << 20;

#[derive(Debug)]
pub struct Options {
    pub allow: UserId,
    pub core: Option<CoreSource>,
    /// 应用准备好的 geo 数据所在的目录
    pub geo: Option<PathBuf>,
}

/// 两个平台相同的部分：状态目录、授权名单、内核和 geo 数据
async fn prepare(layout: &Layout, options: &Options) -> Result<(), String> {
    fsutil::create_private_dir(&layout.state, layout.dev)
        .map_err(|e| format!("cannot create {}: {e}", layout.state.display()))?;
    let path = layout.allowed_users();
    let mut users = AllowedUsers::load(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if users.allow(options.allow.clone()) {
        users.save(&path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    if let Some(core) = &options.core {
        let entry = manifest::install(layout, core.channel, &core.from, &core.sha256)
            .await
            .map_err(|e| format!("cannot install the core: {e}"))?;
        println!("installed the {} core {}", core.channel.as_str(), entry.version);
    }
    if let Some(dir) = &options.geo {
        let count = copy_geo(dir, &layout.geo()).map_err(|e| format!("cannot copy the geo data: {e}"))?;
        println!("copied {count} geo data files");
    }
    Ok(())
}

/// 只复制认识的文件名，缺少的跳过。目录由调用者指定，文件随后会复制进各所有者的内核工作目录，
/// 所以不跟随符号链接，免得把只有 root 能读的文件交给所有者
fn copy_geo(from: &Path, to: &Path) -> io::Result<usize> {
    fsutil::create_dir(to, 0o700)?;
    let mut count = 0;
    for name in GEO_FILES {
        let data = match fsutil::read_untrusted(&from.join(name), MAX_GEO_FILE) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        fsutil::write_atomic(&to.join(name), &data, 0o600)?;
        count += 1;
    }
    Ok(count)
}

/// 把正在运行的二进制复制到 `dir`；运行的就是那个文件时不复制
fn copy_self(exe: &Path, dir: &Path) -> Result<PathBuf, String> {
    let target = dir.join(BINARY_NAME);
    if fs::canonicalize(&target).is_ok_and(|t| t == exe) {
        return Ok(target);
    }
    fsutil::create_dir(dir, 0o755)
        .and_then(|()| fsutil::write_atomic(&target, &fs::read(exe)?, 0o755))
        .map_err(|e| format!("cannot copy the service to {}: {e}", target.display()))?;
    Ok(target)
}

/// 状态、日志和可信内核
fn remove_state(layout: &Layout) -> Result<(), String> {
    remove_dir(&layout.state)?;
    remove_dir(&layout.logs)?;
    remove_dir(&layout.cores)?;
    #[cfg(unix)]
    remove_dir(&layout.run)?;
    Ok(())
}

/// 不跟随符号链接；不存在时什么也不做
fn remove_dir(dir: &Path) -> Result<(), String> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("cannot remove {}: {e}", dir.display())),
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
mod systemd {
    use std::process::Command;

    use super::*;

    const UNIT_NAME: &str = "clash-maid-service.service";
    const UNIT_TEMPLATE: &str = include_str!("../dist/clash-maid-service.service.in");

    /// 服务二进制和 unit 的位置
    #[derive(Debug)]
    pub struct Target {
        /// 正在运行的二进制（已解析符号链接）
        exe: PathBuf,
        /// 软件包自带、默认不启用的二进制和 unit
        package_binary: PathBuf,
        package_unit: PathBuf,
        /// AppImage / tar 包安装时把二进制复制到这里，unit 写到 `unit`
        program: PathBuf,
        unit: PathBuf,
        /// `--root` 时不执行 systemctl，只记下来
        skipped: Option<Vec<String>>,
    }

    impl Target {
        pub fn system(exe: PathBuf) -> Self {
            Self {
                exe,
                package_binary: PathBuf::from("/usr/lib/clash-maid").join(BINARY_NAME),
                package_unit: Path::new("/usr/lib/systemd/system").join(UNIT_NAME),
                program: Path::new("/usr/local/lib").join(crate::layout::SERVICE_NAME),
                unit: Path::new("/etc/systemd/system").join(UNIT_NAME),
                skipped: None,
            }
        }

        pub fn dev(root: &Path, exe: PathBuf) -> Self {
            Self {
                exe,
                package_binary: root.join("package").join(BINARY_NAME),
                package_unit: root.join("package").join(UNIT_NAME),
                program: root.join("program"),
                unit: root.join("systemd").join(UNIT_NAME),
                skipped: Some(Vec::new()),
            }
        }

        fn systemctl(&mut self, args: &[&str]) -> Result<(), String> {
            let line = format!("systemctl {}", args.join(" "));
            if let Some(skipped) = &mut self.skipped {
                println!("skipped (--root): {line}");
                skipped.push(line);
                return Ok(());
            }
            let status =
                Command::new("systemctl").args(args).status().map_err(|e| format!("cannot run systemctl: {e}"))?;
            if status.success() { Ok(()) } else { Err(format!("`{line}` failed ({status})")) }
        }

        /// 删除复制安装的二进制和 unit，返回 unit 是否存在过
        fn remove_copy(&self) -> Result<bool, String> {
            let existed = fs::symlink_metadata(&self.unit).is_ok();
            fsutil::remove_if_exists(&self.unit).map_err(|e| format!("cannot remove {}: {e}", self.unit.display()))?;
            remove_dir(&self.program)?;
            Ok(existed)
        }
    }

    pub async fn install(layout: &Layout, target: &mut Target, options: &Options) -> Result<(), String> {
        prepare(layout, options).await?;
        let packaged =
            target.package_unit.is_file() && fs::canonicalize(&target.package_binary).is_ok_and(|p| p == target.exe);
        if packaged {
            // 软件包自带 unit；以前用复制方式安装过的话，/etc 下的 unit 会盖住它
            target.remove_copy()?;
        } else {
            let binary = copy_self(&target.exe, &target.program)?;
            let text = unit(&binary)?;
            if let Some(dir) = target.unit.parent() {
                fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
            fsutil::write_atomic(&target.unit, text.as_bytes(), 0o644)
                .map_err(|e| format!("cannot write {}: {e}", target.unit.display()))?;
        }
        target.systemctl(&["daemon-reload"])?;
        target.systemctl(&["enable", UNIT_NAME])?;
        // 已经在运行的换成新文件重启；Type=notify，服务就绪后才返回
        target.systemctl(&["restart", UNIT_NAME])?;
        if target.skipped.is_none() {
            println!("the service is installed and running");
        }
        Ok(())
    }

    /// 停用服务并删除复制安装的文件和全部状态；软件包自带的文件留给包管理器
    pub async fn uninstall(layout: &Layout, target: &mut Target) -> Result<(), String> {
        if fs::symlink_metadata(&target.unit).is_ok() || target.package_unit.is_file() {
            target.systemctl(&["disable", "--now", UNIT_NAME])?;
        }
        if target.remove_copy()? {
            target.systemctl(&["daemon-reload"])?;
        }
        remove_state(layout)?;
        println!("the service is uninstalled");
        Ok(())
    }

    /// ExecStart 不加引号，路径中不能有需要转义的字符
    pub fn unit(binary: &Path) -> Result<String, String> {
        let path = binary
            .to_str()
            .filter(|p| p.starts_with('/') && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b)));
        let path = path.ok_or_else(|| format!("{} cannot be used in a systemd unit", binary.display()))?;
        Ok(UNIT_TEMPLATE.replace("@BINARY@", path))
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::PermissionsExt as _;

        use cm_service_ipc::CoreChannel;

        use super::*;
        use crate::testutil;

        fn options(core: Option<CoreSource>, geo: Option<PathBuf>) -> Options {
            Options { allow: UserId::parse("1000").unwrap(), core, geo }
        }

        fn fake_exe(dir: &Path) -> PathBuf {
            let exe = dir.join("bundled").join(BINARY_NAME);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, "service v1").unwrap();
            exe.canonicalize().unwrap()
        }

        #[tokio::test]
        async fn installs_by_copying() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("svc");
            let layout = Layout::dev(&root);
            let exe = fake_exe(dir.path());
            let core = dir.path().join("core");
            fs::write(&core, testutil::FAKE_CORE).unwrap();
            fs::set_permissions(&core, fs::Permissions::from_mode(0o755)).unwrap();
            let sha256 = manifest::sha256_file(&core).unwrap();
            let geo = dir.path().join("geo");
            fs::create_dir(&geo).unwrap();
            fs::write(geo.join("geoip.metadb"), "ip").unwrap();
            fs::write(geo.join("unknown.dat"), "x").unwrap();
            // 符号链接的来源不复制
            std::os::unix::fs::symlink(geo.join("geoip.metadb"), geo.join("GeoIP.dat")).unwrap();
            assert!(copy_geo(&geo, &dir.path().join("copied")).is_err());
            fs::remove_file(geo.join("GeoIP.dat")).unwrap();

            let mut target = Target::dev(&root, exe.clone());
            let source = CoreSource { channel: CoreChannel::Alpha, from: core, sha256 };
            install(&layout, &mut target, &options(Some(source), Some(geo))).await.unwrap();
            let binary = root.join("program").join(BINARY_NAME);
            assert_eq!(fs::read_to_string(&binary).unwrap(), "service v1");
            let text = fs::read_to_string(&target.unit).unwrap();
            assert!(text.contains(&format!("\nExecStart={} run\n", binary.display())), "{text}");
            assert!(text.contains("\nType=notify\n"));
            assert_eq!(
                target.skipped.as_deref().unwrap(),
                [
                    "systemctl daemon-reload",
                    "systemctl enable clash-maid-service.service",
                    "systemctl restart clash-maid-service.service"
                ]
            );
            assert!(AllowedUsers::load(&layout.allowed_users()).unwrap().contains(&UserId::parse("1000").unwrap()));
            assert!(layout.cores.join("maid-mihomo-alpha").is_file());
            assert_eq!(fs::read_to_string(layout.geo().join("geoip.metadb")).unwrap(), "ip");
            assert!(!layout.geo().join("unknown.dat").exists());

            // 再装一次：替换二进制，保留授权名单和内核
            fs::write(&exe, "service v2").unwrap();
            let mut target = Target::dev(&root, exe.clone());
            let other = Options { allow: UserId::parse("1001").unwrap(), core: None, geo: None };
            install(&layout, &mut target, &other).await.unwrap();
            assert_eq!(fs::read_to_string(&binary).unwrap(), "service v2");
            let users = AllowedUsers::load(&layout.allowed_users()).unwrap();
            assert_eq!(users.users.len(), 2);
            assert!(layout.cores.join("maid-mihomo-alpha").is_file());

            // 从复制后的位置运行也可以
            let mut target = Target::dev(&root, binary.canonicalize().unwrap());
            install(&layout, &mut target, &options(None, None)).await.unwrap();
            assert_eq!(fs::read_to_string(&binary).unwrap(), "service v2");

            let mut target = Target::dev(&root, exe);
            uninstall(&layout, &mut target).await.unwrap();
            assert_eq!(
                target.skipped.as_deref().unwrap(),
                ["systemctl disable --now clash-maid-service.service", "systemctl daemon-reload"]
            );
            for path in [&target.unit, &target.program, &layout.state, &layout.cores, &layout.logs] {
                assert!(!path.exists(), "{}", path.display());
            }
            // 没有安装时什么也不做
            let mut target = Target::dev(&root, PathBuf::from("/x"));
            uninstall(&layout, &mut target).await.unwrap();
            assert_eq!(target.skipped.as_deref().unwrap(), [] as [&str; 0]);
        }

        #[tokio::test]
        async fn uses_the_package_files() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("svc");
            let layout = Layout::dev(&root);
            let mut target = Target::dev(&root, PathBuf::new());
            fs::create_dir_all(target.package_unit.parent().unwrap()).unwrap();
            fs::write(&target.package_binary, "packaged").unwrap();
            fs::write(&target.package_unit, unit(&target.package_binary).unwrap()).unwrap();
            target.exe = target.package_binary.canonicalize().unwrap();
            // 之前用复制方式装过
            fs::create_dir_all(target.unit.parent().unwrap()).unwrap();
            fs::write(&target.unit, "old").unwrap();
            fs::create_dir_all(&target.program).unwrap();

            install(&layout, &mut target, &options(None, None)).await.unwrap();
            assert!(!target.unit.exists() && !target.program.exists());
            assert!(target.package_binary.exists() && target.package_unit.exists());
            assert_eq!(target.skipped.as_ref().unwrap()[0], "systemctl daemon-reload");

            target.skipped = Some(Vec::new());
            uninstall(&layout, &mut target).await.unwrap();
            assert_eq!(target.skipped.as_deref().unwrap(), ["systemctl disable --now clash-maid-service.service"]);
            assert!(target.package_binary.exists() && target.package_unit.exists());
            assert!(!layout.state.exists());
        }

        #[test]
        fn writes_the_unit() {
            let text = unit(Path::new("/usr/lib/clash-maid/clash-maid-service")).unwrap();
            assert!(text.contains("\nExecStart=/usr/lib/clash-maid/clash-maid-service run\n"));
            assert!(!text.contains("@BINARY@"));
            for path in ["relative/x", "/opt/my app/x", "/opt/%h/x", "/opt/$X/x"] {
                assert!(unit(Path::new(path)).is_err(), "{path}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod launchd {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    const LABEL: &str = "io.github.msojocs.clash_maid.service";
    const PLIST_NAME: &str = "io.github.msojocs.clash_maid.service.plist";

    #[derive(Debug)]
    pub struct Target {
        exe: PathBuf,
        program: PathBuf,
        plist: PathBuf,
        /// `--root` 时不执行 launchctl，只记下来
        skipped: Option<Vec<String>>,
    }

    impl Target {
        pub fn system(exe: PathBuf) -> Self {
            Self {
                exe,
                program: Path::new("/usr/local/lib").join(crate::layout::SERVICE_NAME),
                plist: Path::new("/Library/LaunchDaemons").join(PLIST_NAME),
                skipped: None,
            }
        }

        pub fn dev(root: &Path, exe: PathBuf) -> Self {
            Self {
                exe,
                program: root.join("program"),
                plist: root.join("LaunchDaemons").join(PLIST_NAME),
                skipped: Some(Vec::new()),
            }
        }

        fn launchctl(&mut self, args: &[&str], ignore_failure: bool) -> Result<(), String> {
            let line = format!("launchctl {}", args.join(" "));
            if let Some(skipped) = &mut self.skipped {
                println!("skipped (--root): {line}");
                skipped.push(line);
                return Ok(());
            }
            let status =
                Command::new("/bin/launchctl").args(args).status().map_err(|e| format!("cannot run launchctl: {e}"))?;
            if status.success() || ignore_failure { Ok(()) } else { Err(format!("`{line}` failed ({status})")) }
        }
    }

    pub async fn install(layout: &Layout, target: &mut Target, options: &Options) -> Result<(), String> {
        prepare(layout, options).await?;
        fsutil::create_dir(&layout.logs, 0o700).map_err(|e| format!("cannot create {}: {e}", layout.logs.display()))?;
        let binary = copy_self(&target.exe, &target.program)?;
        let log_path = layout.logs.join("service.log");
        let text = plist(&binary, &log_path)?;
        if let Some(dir) = target.plist.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        fsutil::write_atomic(&target.plist, text.as_bytes(), 0o644)
            .map_err(|e| format!("cannot write {}: {e}", target.plist.display()))?;
        let service = format!("system/{LABEL}");
        let plist_str =
            target.plist.to_str().ok_or_else(|| format!("{} is not valid UTF-8", target.plist.display()))?.to_owned();
        // 已加载旧服务时先 bootout；未加载时返回非零，忽略
        target.launchctl(&["bootout", &service], true)?;
        target.launchctl(&["bootstrap", "system", &plist_str], false)?;
        target.launchctl(&["kickstart", "-k", &service], false)?;
        if target.skipped.is_none() {
            wait_ready(layout).await?;
            println!("the service is installed and running");
        }
        Ok(())
    }

    pub async fn uninstall(layout: &Layout, target: &mut Target) -> Result<(), String> {
        if fs::symlink_metadata(&target.plist).is_ok() {
            let service = format!("system/{LABEL}");
            target.launchctl(&["bootout", &service], true)?;
            fsutil::remove_if_exists(&target.plist)
                .map_err(|e| format!("cannot remove {}: {e}", target.plist.display()))?;
        }
        remove_dir(&target.program)?;
        remove_state(layout)?;
        println!("the service is uninstalled");
        Ok(())
    }

    async fn wait_ready(layout: &Layout) -> Result<(), String> {
        for _ in 0..50 {
            if cm_service_ipc::client::Client::connect(&layout.endpoint, crate::VERSION).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!("the service did not become ready in time; see {}", layout.logs.join("service.log").display()))
    }

    pub fn plist(binary: &Path, log_path: &Path) -> Result<String, String> {
        let binary = binary.to_str().ok_or_else(|| format!("{} is not valid UTF-8", binary.display()))?;
        let log = log_path.to_str().ok_or_else(|| format!("{} is not valid UTF-8", log_path.display()))?;
        if !binary.starts_with('/') {
            return Err(format!("{binary} must be an absolute path"));
        }
        let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>{LABEL}</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{}</string>\n\
             \t\t<string>run</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             \t<key>KeepAlive</key>\n\
             \t<dict>\n\
             \t\t<key>SuccessfulExit</key>\n\
             \t\t<false/>\n\
             \t</dict>\n\
             \t<key>StandardErrorPath</key>\n\
             \t<string>{}</string>\n\
             </dict>\n\
             </plist>\n",
            escape(binary),
            escape(log),
        ))
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::PermissionsExt as _;

        use cm_service_ipc::CoreChannel;

        use super::*;
        use crate::testutil;

        fn options(core: Option<CoreSource>, geo: Option<PathBuf>) -> Options {
            Options { allow: UserId::parse("501").unwrap(), core, geo }
        }

        #[tokio::test]
        async fn installs_and_uninstalls_launchd_plist() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("svc");
            let layout = Layout::dev(&root);
            let exe = dir.path().join("bundled").join(BINARY_NAME);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, "service v1").unwrap();
            let exe = exe.canonicalize().unwrap();

            let core = dir.path().join("core");
            fs::write(&core, testutil::FAKE_CORE).unwrap();
            fs::set_permissions(&core, fs::Permissions::from_mode(0o755)).unwrap();
            let sha256 = manifest::sha256_file(&core).unwrap();

            let mut target = Target::dev(&root, exe.clone());
            let source = CoreSource { channel: CoreChannel::Stable, from: core, sha256 };
            install(&layout, &mut target, &options(Some(source), None)).await.unwrap();
            let binary = root.join("program").join(BINARY_NAME);
            assert_eq!(fs::read_to_string(&binary).unwrap(), "service v1");
            let text = fs::read_to_string(&target.plist).unwrap();
            assert!(text.contains(&format!("<string>{}</string>", binary.display())), "{text}");
            assert!(text.contains(&format!("<string>{LABEL}</string>")), "{text}");
            let skipped = target.skipped.as_deref().unwrap();
            assert_eq!(skipped.len(), 3);
            assert!(skipped[0].starts_with("launchctl bootout system/"));
            assert!(skipped[1].starts_with("launchctl bootstrap system "));
            assert!(skipped[2].starts_with("launchctl kickstart -k system/"));

            let mut target = Target::dev(&root, exe);
            uninstall(&layout, &mut target).await.unwrap();
            assert_eq!(target.skipped.as_deref().unwrap(), [format!("launchctl bootout system/{LABEL}")]);
            for path in [&target.plist, &target.program, &layout.state, &layout.cores, &layout.logs] {
                assert!(!path.exists(), "{}", path.display());
            }
        }
    }
}

#[cfg(windows)]
mod scm {
    use std::ffi::OsStr;
    use std::process::Command;
    use std::time::Duration;

    use cm_service_ipc::CoreChannel;
    use windows_service::service::{
        Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
        ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    use super::*;
    use crate::layout::SERVICE_NAME;

    const DISPLAY_NAME: &str = "Clash Maid Service";
    const DESCRIPTION: &str = "Runs the mihomo core of clash-maid with administrator rights for the TUN mode.";
    /// 同名的两条入站规则，分别放行 stable 和 alpha 内核（docs/07-platform.md §3）
    const FIREWALL_RULE: &str = "clash-maid-service-core";
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    const ERROR_SERVICE_MARKED_FOR_DELETE: i32 = 1072;
    const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
        .union(ServiceAccess::START)
        .union(ServiceAccess::STOP)
        .union(ServiceAccess::CHANGE_CONFIG)
        .union(ServiceAccess::DELETE);
    const NO_ARGS: &[&OsStr] = &[];

    /// 服务二进制的位置
    #[derive(Debug)]
    pub struct Target {
        /// 正在运行的二进制（已解析符号链接）
        exe: PathBuf,
        /// 服务二进制所在的受保护目录
        program: PathBuf,
        /// `--root`：不注册服务，不改防火墙
        dev: bool,
    }

    impl Target {
        pub fn system(exe: PathBuf) -> Self {
            Self { exe, program: crate::layout::program_dir(), dev: false }
        }

        pub fn dev(root: &Path, exe: PathBuf) -> Self {
            Self { exe, program: root.join("program"), dev: true }
        }
    }

    pub async fn install(layout: &Layout, target: &mut Target, options: &Options) -> Result<(), String> {
        if target.dev {
            prepare(layout, options).await?;
            copy_self(&target.exe, &target.program)?;
            println!("skipped (--root): register the service and add the firewall rules");
            return Ok(());
        }
        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .map_err(|e| format!("cannot open the service manager: {e}"))?;
        let existing = open(&manager)?;
        // 运行中的二进制和内核不能替换
        if let Some(service) = &existing {
            stop(service).await?;
        }
        let binary = match replace_files(layout, target, options).await {
            Ok(binary) => binary,
            Err(e) => {
                if let Some(service) = &existing {
                    let _ = service.start(NO_ARGS);
                }
                return Err(e);
            }
        };
        let info = ServiceInfo {
            name: SERVICE_NAME.into(),
            display_name: DISPLAY_NAME.into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: binary,
            launch_arguments: vec!["run".into()],
            dependencies: Vec::new(),
            // LocalSystem
            account_name: None,
            account_password: None,
        };
        let service = match existing {
            Some(service) => service.change_config(&info).map(|()| service),
            None => create(&manager, &info).await,
        }
        .map_err(|e| format!("cannot register the service: {e}"))?;
        configure(&service).map_err(|e| format!("cannot configure the service: {e}"))?;
        service.start(NO_ARGS).map_err(|e| format!("cannot start the service: {e}"))?;
        wait(&service, ServiceState::Running)
            .await
            .map_err(|e| format!("{e}; see {}", layout.logs.join("service.log").display()))?;
        println!("the service is installed and running");
        Ok(())
    }

    async fn replace_files(layout: &Layout, target: &Target, options: &Options) -> Result<PathBuf, String> {
        prepare(layout, options).await?;
        let binary = copy_self(&target.exe, &target.program)?;
        delete_firewall_rules();
        for file in CoreChannel::ALL.into_iter().flat_map(manifest::core_files) {
            let program = layout.cores.join(file);
            netsh(&[
                "add",
                "rule",
                &format!("name={FIREWALL_RULE}"),
                "dir=in",
                "action=allow",
                "enable=yes",
                "profile=any",
                &format!("program={}", program.display()),
            ])?;
        }
        Ok(binary)
    }

    /// 停止并删除服务、防火墙规则、全部文件
    pub async fn uninstall(layout: &Layout, target: &mut Target) -> Result<(), String> {
        if target.dev {
            println!("skipped (--root): delete the service and the firewall rules");
        } else {
            let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
                .map_err(|e| format!("cannot open the service manager: {e}"))?;
            if let Some(service) = open(&manager)? {
                stop(&service).await?;
                service.delete().map_err(|e| format!("cannot delete the service: {e}"))?;
            }
            delete_firewall_rules();
        }
        remove_state(layout)?;
        // 正在运行的程序不能删除自己
        if fs::canonicalize(&target.program).is_ok_and(|p| target.exe.starts_with(p)) {
            println!("delete {} after this program exits", target.program.display());
        } else {
            remove_dir(&target.program)?;
        }
        println!("the service is uninstalled");
        Ok(())
    }

    fn open(manager: &ServiceManager) -> Result<Option<Service>, String> {
        match manager.open_service(SERVICE_NAME, ACCESS) {
            Ok(service) => Ok(Some(service)),
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                Ok(None)
            }
            Err(e) => Err(format!("cannot open the service: {e}")),
        }
    }

    /// 刚删除的服务在所有句柄关闭之前仍然待删除（repair 先卸载再安装），稍等再试
    async fn create(manager: &ServiceManager, info: &ServiceInfo) -> windows_service::Result<Service> {
        for _ in 0..20 {
            match manager.create_service(info, ACCESS) {
                Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE) => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                result => return result,
            }
        }
        manager.create_service(info, ACCESS)
    }

    fn configure(service: &Service) -> windows_service::Result<()> {
        service.set_description(DESCRIPTION)?;
        // 前两次失败后重启，之后不再重启；一天内没有失败就重新计数
        let restart =
            |secs| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) };
        service.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![
                restart(2),
                restart(10),
                ServiceAction { action_type: ServiceActionType::None, delay: Duration::ZERO },
            ]),
        })?;
        // 以非零退出码停止（例如管道被占用）也算失败
        service.set_failure_actions_on_non_crash_failures(true)?;
        // 关机时留出停止内核的时间
        service.set_preshutdown_timeout(Duration::from_secs(20))
    }

    async fn stop(service: &Service) -> Result<(), String> {
        let state = service.query_status().map_err(|e| format!("cannot query the service: {e}"))?.current_state;
        if state == ServiceState::Stopped {
            return Ok(());
        }
        if state != ServiceState::StopPending {
            service.stop().map_err(|e| format!("cannot stop the service: {e}"))?;
        }
        wait(service, ServiceState::Stopped).await
    }

    /// 最多等 30 秒
    async fn wait(service: &Service, want: ServiceState) -> Result<(), String> {
        for _ in 0..150 {
            let state = service.query_status().map_err(|e| format!("cannot query the service: {e}"))?.current_state;
            if state == want {
                return Ok(());
            }
            if want == ServiceState::Running && state == ServiceState::Stopped {
                return Err("the service stopped right after starting".into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(format!("the service did not become {want:?} in time"))
    }

    /// 规则不存在时 netsh 返回失败，忽略
    fn delete_firewall_rules() {
        let _ = netsh(&["delete", "rule", &format!("name={FIREWALL_RULE}")]);
    }

    /// 提权运行，不从环境变量取系统目录
    fn system_dir() -> PathBuf {
        use std::os::windows::ffi::OsStringExt as _;

        let mut buf = [0u16; 260];
        // SAFETY: 传入的长度就是 buf 的长度
        let len = unsafe {
            windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32)
        } as usize;
        if len == 0 || len >= buf.len() {
            return PathBuf::from(r"C:\Windows\System32");
        }
        PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]))
    }

    fn netsh(args: &[&str]) -> Result<(), String> {
        let output = Command::new(system_dir().join("netsh.exe"))
            .args(["advfirewall", "firewall"])
            .args(args)
            .output()
            .map_err(|e| format!("cannot run netsh: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let message = String::from_utf8_lossy(&output.stdout);
            Err(format!("netsh advfirewall firewall {} failed: {}", args[0], message.trim()))
        }
    }
}
