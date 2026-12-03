//! 安装包（docs/07-platform.md §10）：`cargo xtask bundle --format deb|rpm|tar|appimage`。
//!
//! 以 release 构建主程序和服务，和内置内核、许可证一起放进 `target/bundle-work/` 下的目录，
//! 再交给 `dpkg-deb`、`rpmbuild`、`tar` 或 `mksquashfs`。内核先用 `fetch-core` 下载，或者用参数指定目录。geo 数据由应用在本机下载，不打进安装包。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use cg_platform::install::{INSTALL_KIND_FILE, InstallKind};
use cg_platform::{APP_ID, icon};
use flate2::{Compression, GzBuilder};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HOMEPAGE: &str = env!("CARGO_PKG_REPOSITORY");
/// 相对仓库根目录
const LINUX: &str = "packaging/linux";
const NOTICE: &str = "packaging/NOTICE";
const UNIT_TEMPLATE: &str = "crates/service/dist/clash-master-service.service.in";
const RPM_SPEC: &str = "packaging/linux/rpm/clash-master.spec.in";
/// 软件包中的 `<install>`，服务的 `install` 认这个位置（docs/03-service.md §7）
const PACKAGE_INSTALL_DIR: &str = "usr/lib/clash-master";
const ICON_SIZES: [u32; 8] = [16, 24, 32, 48, 64, 128, 256, 512];
const MAINTAINER: &str = "msojocs <msojocs@users.noreply.github.com>";
/// 运行时 dlopen 的库，dpkg-shlibdeps 看不到（docs/07-platform.md §10.3）
const DEB_DLOPEN: &str = "libvulkan1, libegl1, libwayland-client0, libwayland-egl1";
/// 安装服务用 pkexec（Ubuntu 22.04 上在 policykit-1 里），打开网页和登记 URL scheme 用 xdg-utils
const DEB_RECOMMENDS: &str = "pkexec | policykit-1, xdg-utils";
const DEB_DESCRIPTION: &str = "Proxy client for the mihomo core
 Clash Master is a desktop client for the mihomo proxy core. It imports and
 updates subscriptions, switches proxies, shows the connections, rules and
 logs, and sets the system proxy or the TUN mode.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Deb,
    Rpm,
    Tar,
    AppImage,
}

impl Format {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "deb" => Self::Deb,
            "rpm" => Self::Rpm,
            "tar" => Self::Tar,
            "appimage" => Self::AppImage,
            _ => bail!("unsupported format {s}; supported: deb, rpm, tar, appimage"),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Tar => "tar",
            Self::AppImage => "appimage",
        }
    }
}

pub struct Options {
    pub format: Format,
    /// Rust 的目标三元组，默认为本机
    pub target: Option<String>,
    /// 默认是 `fetch-core` 的输出目录
    pub cores: Option<PathBuf>,
    /// 默认为 `target/bundle`
    pub out: Option<PathBuf>,
}

pub fn bundle(options: Options) -> Result<()> {
    let root = crate::workspace_root()?;
    let target = options.target.as_deref();
    let (os, arch) = match target {
        Some(target) => crate::fetch::parse_target(target)?,
        None => (std::env::consts::OS, std::env::consts::ARCH),
    };
    ensure!(os == "linux", "{} packages are for Linux", options.format.name());
    // 不把过期的第三方许可证清单打进去
    crate::licenses::run(true)?;
    let inputs = Inputs::locate(&root, &options, build(&root, target)?)?;
    let out = options.out.unwrap_or_else(|| root.join("target/bundle"));
    fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let work = root.join("target/bundle-work").join(format!("{}-{arch}", options.format.name()));
    if work.exists() {
        fs::remove_dir_all(&work).with_context(|| format!("removing {}", work.display()))?;
    }
    let file = match options.format {
        Format::Deb => deb(&root, &inputs, arch, &work, &out)?,
        Format::Rpm => rpm(&root, &inputs, arch, &work, &out)?,
        Format::Tar => tar(&root, &inputs, arch, &work, &out)?,
        Format::AppImage => appimage(&root, &inputs, arch, &work, &out)?,
    };
    println!("{}", file.display());
    Ok(())
}

/// 返回 release 构建的输出目录
fn build(root: &Path, target: Option<&str>) -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args(["build", "--release", "--locked", "-p", "clash-master", "-p", "clash-master-service"]);
    if let Some(target) = target {
        cmd.args(["--target", target]);
    }
    ensure!(cmd.status().context("failed to run cargo")?.success(), "the release build failed");
    let dir = std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |dir| root.join(dir));
    Ok(match target {
        Some(target) => dir.join(target).join("release"),
        None => dir.join("release"),
    })
}

/// 打进安装包的程序和数据
struct Inputs {
    app: PathBuf,
    service: PathBuf,
    /// 文件名 → 路径；alpha 内核可能没有下载
    cores: Vec<(&'static str, PathBuf)>,
    core_license: PathBuf,
}

impl Inputs {
    fn locate(root: &Path, options: &Options, release: PathBuf) -> Result<Self> {
        let target = options.target.as_deref();
        let fetch_core = match target {
            Some(target) => format!("run `cargo xtask fetch-core --target {target}` or pass --cores"),
            None => "run `cargo xtask fetch-core` or pass --cores".to_owned(),
        };
        let cores = options.cores.clone().unwrap_or_else(|| crate::fetch::core_dir(root, target));
        let mut core_files = vec![("mihomo", file(cores.join("mihomo"), &fetch_core)?)];
        match file(cores.join("mihomo-alpha"), &fetch_core) {
            Ok(path) => core_files.push(("mihomo-alpha", path)),
            Err(e) => eprintln!("warning: {e}; the package has no alpha core"),
        }
        Ok(Self {
            app: file(release.join("clash-master"), "the release build did not produce it")?,
            service: file(release.join("clash-master-service"), "the release build did not produce it")?,
            cores: core_files,
            core_license: file(cores.join("LICENSE"), &fetch_core)?,
        })
    }
}

/// 跟随符号链接，最后必须是普通文件
fn file(path: PathBuf, hint: &str) -> Result<PathBuf> {
    ensure!(path.is_file(), "{} is missing; {hint}", path.display());
    Ok(path)
}

/// 安装包的目录树；每个文件写入时就定好权限，目录最后统一改成 0755
struct Tree {
    root: PathBuf,
}

impl Tree {
    fn put(&self, path: &str, data: impl AsRef<[u8]>, mode: u32) -> Result<()> {
        let path = self.parent_of(path)?;
        fs::write(&path, data).with_context(|| format!("writing {}", path.display()))?;
        set_mode(&path, mode)
    }

    fn copy(&self, path: &str, from: &Path, mode: u32) -> Result<()> {
        let path = self.parent_of(path)?;
        fs::copy(from, &path).with_context(|| format!("copying {} to {}", from.display(), path.display()))?;
        set_mode(&path, mode)
    }

    #[cfg(unix)]
    fn link(&self, path: &str, target: &str) -> Result<()> {
        let path = self.parent_of(path)?;
        std::os::unix::fs::symlink(target, &path).with_context(|| format!("linking {}", path.display()))
    }

    #[cfg(not(unix))]
    fn link(&self, path: &str, _: &str) -> Result<()> {
        bail!("cannot create the symbolic link {path} on this system")
    }

    fn parent_of(&self, path: &str) -> Result<PathBuf> {
        let path = self.root.join(path);
        let dir = path.parent().context("no parent directory")?;
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(path)
    }

    /// 相对路径，按名字排序
    fn files(&self) -> Result<Vec<PathBuf>> {
        let (mut files, _) = walk(&self.root)?;
        files.sort();
        Ok(files.into_iter().map(|path| path.strip_prefix(&self.root).map(Path::to_owned)).collect::<Result<_, _>>()?)
    }

    fn fix_dirs(&self) -> Result<()> {
        let (_, dirs) = walk(&self.root)?;
        dirs.iter().chain([&self.root]).try_for_each(|dir| set_mode(dir, 0o755))
    }
}

/// 全部文件和目录（不含 `dir` 本身）
fn walk(dir: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            let (sub_files, sub_dirs) = walk(&path)?;
            dirs.push(path);
            files.extend(sub_files);
            dirs.extend(sub_dirs);
        } else {
            files.push(path);
        }
    }
    Ok((files, dirs))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).with_context(|| format!("chmod {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

/// `<install>` 中的文件：服务程序、内核和 install-kind
fn install_files(tree: &Tree, dir: &str, inputs: &Inputs, kind: InstallKind) -> Result<()> {
    let at = |name: &str| if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
    tree.copy(&at("clash-master-service"), &inputs.service, 0o755)?;
    for (name, path) in &inputs.cores {
        tree.copy(&at(&format!("cores/{name}")), path, 0o755)?;
    }
    tree.put(&at(INSTALL_KIND_FILE), format!("{}\n", kind.as_str()), 0o644)
}

fn deb(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let deb_arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => bail!("no Debian architecture for {arch}"),
    };
    let linux = root.join(LINUX);

    // dpkg-shlibdeps 要在有 debian/control 的目录里运行，包的内容按惯例放在 debian/<包名>/
    let tree = Tree { root: work.join("debian/clash-master") };
    fs::create_dir_all(&tree.root).with_context(|| format!("creating {}", tree.root.display()))?;
    fs::write(work.join("debian/control"), "Source: clash-master\n\nPackage: clash-master\nArchitecture: any\n")
        .context("writing debian/control")?;
    package_files(root, &tree, inputs, InstallKind::Deb)?;
    tree.copy("usr/share/doc/clash-master/copyright", &linux.join("deb/copyright"), 0o644)?;
    let licenses = fs::read(root.join(crate::licenses::OUTPUT)).context("reading the third-party licenses")?;
    tree.put("usr/share/doc/clash-master/THIRD-PARTY-LICENSES.txt.gz", gzip(&licenses)?, 0o644)?;

    // 先于 DEBIAN/ 统计，它不算包的内容
    let files = tree.files()?;
    let md5sums = md5sums(&tree.root, &files)?;
    let size = installed_size(&tree.root, &files)?;
    // dpkg-shlibdeps 靠 DEBIAN/ 认出包的根目录
    fs::create_dir(tree.root.join("DEBIAN")).context("creating DEBIAN")?;
    let depends = shlibdeps(work, &["usr/bin/clash-master", &format!("{PACKAGE_INSTALL_DIR}/clash-master-service")])?;
    let control = format!(
        "Package: clash-master\n\
         Version: {version}\n\
         Architecture: {deb_arch}\n\
         Maintainer: {MAINTAINER}\n\
         Installed-Size: {size}\n\
         Depends: {depends}, {DEB_DLOPEN}\n\
         Recommends: {DEB_RECOMMENDS}\n\
         Section: net\n\
         Priority: optional\n\
         Homepage: {HOMEPAGE}\n\
         Description: {DEB_DESCRIPTION}\n",
        version = package_version(VERSION),
    );
    tree.put("DEBIAN/control", control, 0o644)?;
    tree.put("DEBIAN/md5sums", md5sums, 0o644)?;
    tree.copy("DEBIAN/postinst", &linux.join("deb/postinst"), 0o755)?;
    tree.copy("DEBIAN/prerm", &linux.join("deb/prerm"), 0o755)?;
    tree.fix_dirs()?;

    let file = out.join(format!("clash-master_{}_{deb_arch}.deb", package_version(VERSION)));
    let status = Command::new("dpkg-deb")
        .args(["--root-owner-group", "-Zxz", "--build"])
        .arg(&tree.root)
        .arg(&file)
        .status()
        .context("failed to run dpkg-deb")?;
    ensure!(status.success(), "dpkg-deb failed");
    Ok(file)
}

/// 用 rpmbuild 打包：库依赖由它从 ELF 中自动生成，dlopen 的库写在 spec 模板里
fn rpm(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let tree = Tree { root: work.join("root") };
    package_files(root, &tree, inputs, InstallKind::Rpm)?;
    let licenses = "usr/share/licenses/clash-master";
    tree.copy(&format!("{licenses}/LICENSE"), &root.join("LICENSE"), 0o644)?;
    tree.copy(&format!("{licenses}/LICENSE.mihomo"), &inputs.core_license, 0o644)?;
    tree.copy(&format!("{licenses}/THIRD-PARTY-LICENSES.txt"), &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy(&format!("{licenses}/NOTICE"), &root.join(NOTICE), 0o644)?;
    tree.fix_dirs()?;

    // 只拥有自己的目录，hicolor 等系统目录属于别的包
    let dirs = [PACKAGE_INSTALL_DIR.to_owned(), format!("{PACKAGE_INSTALL_DIR}/cores"), licenses.to_owned()];
    let mut files: Vec<String> = dirs.iter().map(|dir| format!("%dir /{dir}")).collect();
    for file in tree.files()? {
        let file = file.to_str().context("the file name is not UTF-8")?;
        let license = if file.starts_with(licenses) { "%license " } else { "" };
        files.push(format!("{license}/{file}"));
    }
    let stage = tree.root.to_str().context("the work directory is not UTF-8")?;
    ensure!(!stage.contains('\''), "the work directory {stage} contains a quote");
    let template = fs::read_to_string(root.join(RPM_SPEC)).with_context(|| format!("reading {RPM_SPEC}"))?;
    let fields =
        [("@VERSION@", package_version(VERSION)), ("@URL@", HOMEPAGE.to_owned()), ("@STAGE@", stage.to_owned())];
    let mut spec = template;
    for (placeholder, value) in fields.into_iter().chain([("@FILES@", files.join("\n"))]) {
        ensure!(spec.contains(placeholder), "{RPM_SPEC} has no {placeholder}");
        spec = spec.replace(placeholder, &value);
    }
    let spec_path = work.join("clash-master.spec");
    fs::write(&spec_path, spec).with_context(|| format!("writing {}", spec_path.display()))?;

    let topdir = work.join("rpmbuild");
    // 没有构建依赖要检查；--nodeps 也免得在没有 rpm 数据库的系统上报错
    let status = Command::new("rpmbuild")
        .args(["-bb", "--nodeps", "--target", arch, "--define"])
        .arg(format!("_topdir {}", topdir.display()))
        .arg(&spec_path)
        .status()
        .context("failed to run rpmbuild; it is in the rpm package")?;
    ensure!(status.success(), "rpmbuild failed");
    let name = rpm_name(VERSION, arch);
    let file = out.join(&name);
    let built = topdir.join("RPMS").join(arch).join(&name);
    fs::copy(&built, &file).with_context(|| format!("copying {} to {}", built.display(), file.display()))?;
    Ok(file)
}

pub fn rpm_name(version: &str, arch: &str) -> String {
    format!("clash-master-{}-1.{arch}.rpm", package_version(version))
}

/// 解压后是一个 `clash-master/` 目录，程序和 `<install>` 在同一层
fn tar(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let tree = Tree { root: work.join("clash-master") };
    tree.copy("clash-master", &inputs.app, 0o755)?;
    install_files(&tree, "", inputs, InstallKind::Tar)?;
    tree.copy("LICENSE", &root.join("LICENSE"), 0o644)?;
    tree.copy("LICENSE.mihomo", &inputs.core_license, 0o644)?;
    tree.copy("THIRD-PARTY-LICENSES.txt", &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy("NOTICE", &root.join(NOTICE), 0o644)?;
    tree.fix_dirs()?;

    let file = out.join(format!("clash-master_{VERSION}_linux-{arch}.tar.gz"));
    let part = file.with_extension("part");
    let output = fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    // GNU tar；gzip 的 -n 不记录时间
    let mut child = Command::new("tar")
        .current_dir(work)
        .args(["--create", "--file=-", "--sort=name", "--owner=0", "--group=0", "--numeric-owner", "clash-master"])
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to run tar")?;
    let archive = child.stdout.take().context("no tar output")?;
    let gzip = Command::new("gzip").args(["-n", "-9"]).stdin(archive).stdout(output).status();
    let tar = child.wait().context("failed to run tar")?;
    ensure!(tar.success() && gzip.context("failed to run gzip")?.success(), "creating {} failed", file.display());
    fs::rename(&part, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

/// 解压后的目录（AppDir）与软件包的布局相同，根目录另有入口 `AppRun`、桌面文件和图标；
/// 用 mksquashfs 打包后接在 type2 runtime 后面。polkit 策略要装进系统目录才有用，不放进去
fn appimage(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let runtime = crate::fetch::appimage_runtime(root, arch)?;
    let linux = root.join(LINUX);
    let metainfo = metainfo(&linux)?;
    let tree = Tree { root: work.join("AppDir") };
    tree.copy("usr/bin/clash-master", &inputs.app, 0o755)?;
    install_files(&tree, PACKAGE_INSTALL_DIR, inputs, InstallKind::AppImage)?;
    desktop_files(&tree, &linux, &metainfo)?;
    let doc = "usr/share/doc/clash-master";
    tree.copy(&format!("{doc}/LICENSE"), &root.join("LICENSE"), 0o644)?;
    tree.copy(&format!("{doc}/LICENSE.mihomo"), &inputs.core_license, 0o644)?;
    tree.put(&format!("{doc}/LICENSE.appimage-runtime"), &runtime.license, 0o644)?;
    tree.copy(&format!("{doc}/THIRD-PARTY-LICENSES.txt"), &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy(&format!("{doc}/NOTICE"), &root.join(NOTICE), 0o644)?;
    tree.link("AppRun", "usr/bin/clash-master")?;
    tree.copy(&format!("{APP_ID}.desktop"), &linux.join(format!("{APP_ID}.desktop")), 0o644)?;
    tree.put(&format!("{APP_ID}.png"), icon::png(icon::APP_COLOR, 256), 0o644)?;
    tree.link(".DirIcon", &format!("{APP_ID}.png"))?;
    tree.fix_dirs()?;

    // runtime 内置的 squashfuse 支持 zstd；SOURCE_DATE_EPOCH 由 mksquashfs 自己读取
    let squashfs = work.join("AppDir.squashfs");
    let status = Command::new("mksquashfs")
        .arg(&tree.root)
        .arg(&squashfs)
        .args(["-noappend", "-all-root", "-no-xattrs", "-comp", "zstd", "-b", "1048576", "-no-progress"])
        .status()
        .context("failed to run mksquashfs; it is in squashfs-tools")?;
    ensure!(status.success(), "mksquashfs failed");
    let file = out.join(appimage_name(VERSION, arch));
    let part = file.with_extension("part");
    let mut image = runtime.runtime;
    image.extend(fs::read(&squashfs).with_context(|| format!("reading {}", squashfs.display()))?);
    fs::write(&part, image).with_context(|| format!("writing {}", part.display()))?;
    set_mode(&part, 0o755)?;
    fs::rename(&part, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

pub fn appimage_name(version: &str, arch: &str) -> String {
    format!("clash-master_{version}_{arch}.AppImage")
}

/// deb 和 rpm 共有的文件：程序、`<install>`、systemd unit、桌面文件和 polkit 策略
fn package_files(root: &Path, tree: &Tree, inputs: &Inputs, kind: InstallKind) -> Result<()> {
    let linux = root.join(LINUX);
    let metainfo = metainfo(&linux)?;
    tree.copy("usr/bin/clash-master", &inputs.app, 0o755)?;
    install_files(tree, PACKAGE_INSTALL_DIR, inputs, kind)?;
    let service = format!("/{PACKAGE_INSTALL_DIR}/clash-master-service");
    tree.put("usr/lib/systemd/system/clash-master-service.service", unit(root, &service)?, 0o644)?;
    desktop_files(tree, &linux, &metainfo)?;
    tree.copy(&format!("usr/share/polkit-1/actions/{APP_ID}.policy"), &linux.join(format!("{APP_ID}.policy")), 0o644)
}

/// AppStream 元数据，必须写了本版本的 `<release>`
fn metainfo(linux: &Path) -> Result<String> {
    let path = linux.join(format!("{APP_ID}.metainfo.xml"));
    let metainfo = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        metainfo.contains(&format!("<release version=\"{VERSION}\"")),
        "{} has no <release> for {VERSION}",
        path.display()
    );
    Ok(metainfo)
}

/// 桌面文件、AppStream 元数据和 hicolor 图标
fn desktop_files(tree: &Tree, linux: &Path, metainfo: &str) -> Result<()> {
    tree.copy(&format!("usr/share/applications/{APP_ID}.desktop"), &linux.join(format!("{APP_ID}.desktop")), 0o644)?;
    tree.put(&format!("usr/share/metainfo/{APP_ID}.metainfo.xml"), metainfo, 0o644)?;
    for size in ICON_SIZES {
        let path = format!("usr/share/icons/hicolor/{size}x{size}/apps/{APP_ID}.png");
        tree.put(&path, icon::png(icon::APP_COLOR, size), 0o644)?;
    }
    tree.put(&format!("usr/share/icons/hicolor/scalable/apps/{APP_ID}.svg"), icon::svg(icon::APP_COLOR), 0o644)
}

/// 由模板生成软件包自带的 unit
fn unit(root: &Path, binary: &str) -> Result<String> {
    let template = fs::read_to_string(root.join(UNIT_TEMPLATE)).with_context(|| format!("reading {UNIT_TEMPLATE}"))?;
    ensure!(template.contains("@BINARY@"), "{UNIT_TEMPLATE} has no @BINARY@");
    Ok(template.replace("@BINARY@", binary))
}

/// semver 的预发布版本排在正式版之前，deb 和 rpm 里都要用 `~` 才是这个顺序
pub fn package_version(version: &str) -> String {
    version.replacen('-', "~", 1)
}

/// 动态库依赖，例如 `libc6 (>= 2.34), libxcb1`
fn shlibdeps(work: &Path, binaries: &[&str]) -> Result<String> {
    let mut cmd = Command::new("dpkg-shlibdeps");
    cmd.current_dir(work).arg("-O");
    for binary in binaries {
        cmd.arg(format!("-edebian/clash-master/{binary}"));
    }
    let output = cmd.output().context("failed to run dpkg-shlibdeps; it is in dpkg-dev")?;
    std::io::stderr().write_all(&output.stderr)?;
    ensure!(
        output.status.success(),
        "dpkg-shlibdeps failed; packaging for another architecture needs its libraries installed"
    );
    String::from_utf8(output.stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("shlibs:Depends="))
        .map(str::to_owned)
        .context("dpkg-shlibdeps found no dependencies")
}

fn md5sums(dir: &Path, files: &[PathBuf]) -> Result<Vec<u8>> {
    let output = Command::new("md5sum").current_dir(dir).args(files).output().context("failed to run md5sum")?;
    ensure!(output.status.success(), "md5sum failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(output.stdout)
}

/// 单位 KiB：每个文件向上取整，每个目录算 1，与 dpkg-gencontrol 的算法相同
fn installed_size(dir: &Path, files: &[PathBuf]) -> Result<u64> {
    let mut size = walk(dir)?.1.len() as u64;
    for file in files {
        size += fs::symlink_metadata(dir.join(file))?.len().div_ceil(1024);
    }
    Ok(size)
}

fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzBuilder::new().write(Vec::new(), Compression::best());
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_versions_sort_prereleases_first() {
        assert_eq!(package_version("0.1.0"), "0.1.0");
        assert_eq!(package_version("0.2.0-alpha.1"), "0.2.0~alpha.1");
        assert_eq!(package_version("0.2.0-rc-1"), "0.2.0~rc-1");
        assert_eq!(rpm_name("0.2.0-alpha.1", "aarch64"), "clash-master-0.2.0~alpha.1-1.aarch64.rpm");
    }

    #[test]
    fn unit_points_at_the_package_binary() {
        let root = crate::workspace_root().unwrap();
        let text = unit(&root, "/usr/lib/clash-master/clash-master-service").unwrap();
        assert!(text.contains("\nExecStart=/usr/lib/clash-master/clash-master-service run\n"), "{text}");
        assert!(!text.contains("@BINARY@"));
    }

    #[test]
    fn tree_sets_modes_and_lists_files() {
        let dir = std::env::temp_dir().join(format!("cg-xtask-tree-{}", std::process::id()));
        let tree = Tree { root: dir.join("pkg") };
        tree.put("usr/bin/a", "a", 0o755).unwrap();
        tree.put("usr/share/b", vec![0; 1025], 0o644).unwrap();
        tree.fix_dirs().unwrap();
        let files = tree.files().unwrap();
        assert_eq!(files, [PathBuf::from("usr/bin/a"), PathBuf::from("usr/share/b")]);
        // 两个文件 1 + 2 KiB，三个目录
        assert_eq!(installed_size(&tree.root, &files).unwrap(), 6);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &str| fs::metadata(tree.root.join(path)).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode("usr/bin/a"), mode("usr/share/b"), mode("usr/bin")), (0o755, 0o644, 0o755));
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
