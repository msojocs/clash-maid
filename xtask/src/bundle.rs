//! 安装包（docs/07-platform.md §10）：`cargo xtask bundle --format deb|rpm|tar|appimage|nsis|zip|dmg`。
//!
//! 以 release 构建主程序和服务，和内置内核、许可证一起放进 `target/bundle-work/` 下的目录，
//! 再交给 `dpkg-deb`、`rpmbuild`、`tar`、`mksquashfs`、`makensis` 或 `hdiutil`，便携版的 zip 自己写。
//! 内核先用 `fetch-core` 下载，或者用参数指定目录。geo 数据由应用在本机下载，不打进安装包。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use cm_platform::install::{INSTALL_KIND_FILE, InstallKind};
use cm_platform::{APP_ID, APP_NAME, icon};
use flate2::{Compression, GzBuilder};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HOMEPAGE: &str = env!("CARGO_PKG_REPOSITORY");
/// 相对仓库根目录
const LINUX: &str = "packaging/linux";
const NOTICE: &str = "packaging/NOTICE";
const NSIS_SCRIPT: &str = "packaging/windows/clash-maid.nsi";
/// 与 `cm_config::paths::PORTABLE_MARKER` 相同；不为一个常量依赖 cm-config
const PORTABLE_MARKER: &str = ".portable";
const UNIT_TEMPLATE: &str = "crates/service/dist/clash-maid-service.service.in";
const RPM_SPEC: &str = "packaging/linux/rpm/clash-maid.spec.in";
/// 软件包中的 `<install>`，服务的 `install` 认这个位置（docs/03-service.md §7）
const PACKAGE_INSTALL_DIR: &str = "usr/lib/clash-maid";
const ICON_SIZES: [u32; 8] = [16, 24, 32, 48, 64, 128, 256, 512];
/// 与 crates/app/build.rs 嵌入 exe 的图标相同
const WINDOWS_ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
const MAINTAINER: &str = "msojocs <msojocs@users.noreply.github.com>";
/// 运行时 dlopen 的库，dpkg-shlibdeps 看不到（docs/07-platform.md §10.3）
const DEB_DLOPEN: &str = "libvulkan1, libegl1, libwayland-client0, libwayland-egl1";
/// 安装服务用 pkexec（Ubuntu 22.04 上在 policykit-1 里），打开网页和登记 URL scheme 用 xdg-utils
const DEB_RECOMMENDS: &str = "pkexec | policykit-1, xdg-utils";
const DEB_DESCRIPTION: &str = "Proxy client for the mihomo core
 Clash Maid is a desktop client for the mihomo proxy core. It imports and
 updates subscriptions, switches proxies, shows the connections, rules and
 logs, and sets the system proxy or the TUN mode.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Deb,
    Rpm,
    Tar,
    AppImage,
    /// Windows 安装程序
    Nsis,
    /// Windows 便携版
    Zip,
    /// macOS 磁盘映像（含 `.app` 应用包）
    Dmg,
}

impl Format {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "deb" => Self::Deb,
            "rpm" => Self::Rpm,
            "tar" => Self::Tar,
            "appimage" => Self::AppImage,
            "nsis" => Self::Nsis,
            "zip" => Self::Zip,
            "dmg" => Self::Dmg,
            _ => bail!("unsupported format {s}; supported: deb, rpm, tar, appimage, nsis, zip, dmg"),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Tar => "tar",
            Self::AppImage => "appimage",
            Self::Nsis => "nsis",
            Self::Zip => "zip",
            Self::Dmg => "dmg",
        }
    }

    fn os(self) -> &'static str {
        match self {
            Self::Deb | Self::Rpm | Self::Tar | Self::AppImage => "linux",
            Self::Nsis | Self::Zip => "windows",
            Self::Dmg => "macos",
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
    let format = options.format;
    ensure!(os == format.os(), "{} packages are for {}; pass --target", format.name(), format.os());
    // 不把过期的第三方许可证清单打进去
    crate::licenses::run(true)?;
    let inputs = Inputs::locate(&root, &options, os, build(&root, target)?)?;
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
        Format::Nsis => nsis(&root, &inputs, arch, &work, &out)?,
        Format::Zip => portable(&root, &inputs, arch, &work, &out)?,
        Format::Dmg => dmg(&root, &inputs, arch, &work, &out)?,
    };
    println!("{}", file.display());
    Ok(())
}

/// 返回 release 构建的输出目录
fn build(root: &Path, target: Option<&str>) -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args(["build", "--release", "--locked", "-p", "clash-maid", "-p", "clash-maid-service"]);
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
    /// 可执行文件的后缀，Windows 上是 `.exe`
    exe: &'static str,
    app: PathBuf,
    service: PathBuf,
    /// 不带后缀的文件名 → 路径；alpha 内核可能没有下载
    cores: Vec<(&'static str, PathBuf)>,
    core_license: PathBuf,
}

impl Inputs {
    fn locate(root: &Path, options: &Options, os: &str, release: PathBuf) -> Result<Self> {
        let target = options.target.as_deref();
        let exe = if os == "windows" { ".exe" } else { "" };
        let fetch_core = match target {
            Some(target) => format!("run `cargo xtask fetch-core --target {target}` or pass --cores"),
            None => "run `cargo xtask fetch-core` or pass --cores".to_owned(),
        };
        let cores = options.cores.clone().unwrap_or_else(|| crate::fetch::core_dir(root, target));
        let mut core_files = vec![("maid-mihomo", file(cores.join(format!("maid-mihomo{exe}")), &fetch_core)?)];
        match file(cores.join(format!("maid-mihomo-alpha{exe}")), &fetch_core) {
            Ok(path) => core_files.push(("maid-mihomo-alpha", path)),
            Err(e) => eprintln!("warning: {e}; the package has no alpha core"),
        }
        let built = "the release build did not produce it";
        Ok(Self {
            exe,
            app: file(release.join(format!("clash-maid{exe}")), built)?,
            service: file(release.join(format!("clash-maid-service{exe}")), built)?,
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
    tree.copy(&at(&format!("clash-maid-service{}", inputs.exe)), &inputs.service, 0o755)?;
    for (name, path) in &inputs.cores {
        tree.copy(&at(&format!("cores/{name}{}", inputs.exe)), path, 0o755)?;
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
    let tree = Tree { root: work.join("debian/clash-maid") };
    fs::create_dir_all(&tree.root).with_context(|| format!("creating {}", tree.root.display()))?;
    fs::write(work.join("debian/control"), "Source: clash-maid\n\nPackage: clash-maid\nArchitecture: any\n")
        .context("writing debian/control")?;
    package_files(root, &tree, inputs, InstallKind::Deb)?;
    tree.copy("usr/share/doc/clash-maid/copyright", &linux.join("deb/copyright"), 0o644)?;
    let licenses = fs::read(root.join(crate::licenses::OUTPUT)).context("reading the third-party licenses")?;
    tree.put("usr/share/doc/clash-maid/THIRD-PARTY-LICENSES.txt.gz", gzip(&licenses)?, 0o644)?;

    // 先于 DEBIAN/ 统计，它不算包的内容
    let files = tree.files()?;
    let md5sums = md5sums(&tree.root, &files)?;
    let size = installed_size(&tree.root, &files)?;
    // dpkg-shlibdeps 靠 DEBIAN/ 认出包的根目录
    fs::create_dir(tree.root.join("DEBIAN")).context("creating DEBIAN")?;
    let depends = shlibdeps(work, &["usr/bin/clash-maid", &format!("{PACKAGE_INSTALL_DIR}/clash-maid-service")])?;
    let control = format!(
        "Package: clash-maid\n\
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

    let file = out.join(format!("clash-maid_{}_{deb_arch}.deb", package_version(VERSION)));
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
    let licenses = "usr/share/licenses/clash-maid";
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
    let spec_path = work.join("clash-maid.spec");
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
    format!("clash-maid-{}-1.{arch}.rpm", package_version(version))
}

/// 解压后是一个 `clash-maid/` 目录，程序和 `<install>` 在同一层
fn tar(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let tree = Tree { root: work.join("clash-maid") };
    tree.copy("clash-maid", &inputs.app, 0o755)?;
    install_files(&tree, "", inputs, InstallKind::Tar)?;
    tree.copy("LICENSE", &root.join("LICENSE"), 0o644)?;
    tree.copy("LICENSE.mihomo", &inputs.core_license, 0o644)?;
    tree.copy("THIRD-PARTY-LICENSES.txt", &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy("NOTICE", &root.join(NOTICE), 0o644)?;
    tree.fix_dirs()?;

    let file = out.join(format!("clash-maid_{VERSION}_linux-{arch}.tar.gz"));
    let part = file.with_extension("part");
    let output = fs::File::create(&part).with_context(|| format!("creating {}", part.display()))?;
    // GNU tar；gzip 的 -n 不记录时间
    let mut child = Command::new("tar")
        .current_dir(work)
        .args(["--create", "--file=-", "--sort=name", "--owner=0", "--group=0", "--numeric-owner", "clash-maid"])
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
    tree.copy("usr/bin/clash-maid", &inputs.app, 0o755)?;
    install_files(&tree, PACKAGE_INSTALL_DIR, inputs, InstallKind::AppImage)?;
    desktop_files(&tree, &linux, &metainfo)?;
    let doc = "usr/share/doc/clash-maid";
    tree.copy(&format!("{doc}/LICENSE"), &root.join("LICENSE"), 0o644)?;
    tree.copy(&format!("{doc}/LICENSE.mihomo"), &inputs.core_license, 0o644)?;
    tree.put(&format!("{doc}/LICENSE.appimage-runtime"), &runtime.license, 0o644)?;
    tree.copy(&format!("{doc}/THIRD-PARTY-LICENSES.txt"), &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy(&format!("{doc}/NOTICE"), &root.join(NOTICE), 0o644)?;
    tree.link("AppRun", "usr/bin/clash-maid")?;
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
    format!("clash-maid_{version}_{arch}.AppImage")
}

/// Windows 的安装目录：程序、服务、内核、install-kind 和许可证，许可证加上 `.txt` 方便用记事本打开
fn windows_files(root: &Path, tree: &Tree, inputs: &Inputs, kind: InstallKind) -> Result<()> {
    tree.copy("clash-maid.exe", &inputs.app, 0o755)?;
    install_files(tree, "", inputs, kind)?;
    tree.copy("LICENSE.txt", &root.join("LICENSE"), 0o644)?;
    tree.copy("LICENSE.mihomo.txt", &inputs.core_license, 0o644)?;
    tree.copy("THIRD-PARTY-LICENSES.txt", &root.join(crate::licenses::OUTPUT), 0o644)?;
    tree.copy("NOTICE.txt", &root.join(NOTICE), 0o644)
}

/// 用 makensis 编译 [`NSIS_SCRIPT`]，文件的位置和版本号用 `-D` 传进去
fn nsis(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let tree = Tree { root: work.join("files") };
    windows_files(root, &tree, inputs, InstallKind::Nsis)?;
    let icon_file = work.join("clash-maid.ico");
    fs::write(&icon_file, icon::ico(icon::APP_COLOR, &WINDOWS_ICON_SIZES)).context("writing the icon")?;
    let wizard_file = work.join("wizard.bmp");
    fs::write(&wizard_file, wizard_bitmap()).context("writing the wizard bitmap")?;
    let name = setup_name(VERSION, arch);
    // 叫 setup.exe 时 makensis 会警告：Windows 会给它加载兼容性补丁
    let part = work.join(&name);
    let defines = [
        ("VERSION", VERSION.to_owned()),
        ("VI_VERSION", numeric_version(VERSION)),
        ("ARCH", windows_arch(arch).to_owned()),
        ("APP_ID", APP_ID.to_owned()),
        ("HOMEPAGE", HOMEPAGE.to_owned()),
        ("SOURCE", utf8(&tree.root)?.to_owned()),
        ("ICON", utf8(&icon_file)?.to_owned()),
        ("WIZARD", utf8(&wizard_file)?.to_owned()),
        ("OUTFILE", utf8(&part)?.to_owned()),
    ];
    // 选项要写在脚本前面；警告也当作错误
    let mut cmd = Command::new(makensis());
    cmd.args(["-V2", "-WX", "-INPUTCHARSET", "UTF8"]);
    for (name, value) in defines {
        cmd.arg(format!("-D{name}={value}"));
    }
    let status = cmd.arg(root.join(NSIS_SCRIPT)).status().context("failed to run makensis; install NSIS 3")?;
    ensure!(status.success(), "makensis failed");
    let file = out.join(name);
    fs::rename(&part, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

/// 完成页左侧的图片：白底，上方是应用图标。24 位 BMP，行从下往上存
///
/// 安装程序按控件高度等比缩放它（`AspectFitHeight`），控件的宽高比随字体和 DPI 变化，图片比控件窄一些，
/// 露出的部分是同样白色的页面背景
fn wizard_bitmap() -> Vec<u8> {
    const WIDTH: u32 = 140;
    const HEIGHT: u32 = 314;
    const ICON: u32 = 96;
    const TOP: u32 = 64;
    const BACKGROUND: [u8; 3] = [0xff, 0xff, 0xff];
    let icon = icon::rgba(icon::APP_COLOR, ICON);
    let left = (WIDTH - ICON) / 2;
    // 每行 140 × 3 字节，正好是 4 的倍数，不用补齐
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 3) as usize);
    for y in (0..HEIGHT).rev() {
        for x in 0..WIDTH {
            let mut rgb = BACKGROUND;
            if (left..left + ICON).contains(&x) && (TOP..TOP + ICON).contains(&y) {
                let i = (((y - TOP) * ICON + x - left) * 4) as usize;
                let alpha = u32::from(icon[i + 3]);
                for (c, &value) in rgb.iter_mut().zip(&icon[i..i + 3]) {
                    *c = ((u32::from(value) * alpha + u32::from(*c) * (255 - alpha)) / 255) as u8;
                }
            }
            let [r, g, b] = rgb;
            pixels.extend([b, g, r]);
        }
    }
    // 文件头 14 字节，BITMAPINFOHEADER 40 字节
    let mut out = b"BM".to_vec();
    out.extend((54 + pixels.len() as u32).to_le_bytes());
    out.extend([0; 4]);
    out.extend(54u32.to_le_bytes());
    out.extend(40u32.to_le_bytes());
    out.extend(WIDTH.to_le_bytes());
    out.extend(HEIGHT.to_le_bytes());
    // 1 个平面，每像素 24 位，不压缩；其余字段为 0
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend([0; 24]);
    out.extend(pixels);
    out
}

/// 环境变量 `MAKENSIS`，然后是 NSIS 在 Windows 上的默认安装位置，最后在 PATH 中查找
fn makensis() -> PathBuf {
    if let Some(path) = std::env::var_os("MAKENSIS").filter(|path| !path.is_empty()) {
        return path.into();
    }
    if cfg!(windows)
        && let Some(dir) = std::env::var_os("ProgramFiles(x86)")
    {
        let installed = Path::new(&dir).join(r"NSIS\makensis.exe");
        if installed.is_file() {
            return installed;
        }
    }
    "makensis".into()
}

/// 解压后是一个 `clash-maid/` 目录，带 `.portable` 标记和空的 `data/`（docs/04-config.md §1）
fn portable(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let tree = Tree { root: work.join("clash-maid") };
    windows_files(root, &tree, inputs, InstallKind::Portable)?;
    tree.put(PORTABLE_MARKER, "", 0o644)?;
    fs::create_dir_all(tree.root.join("data")).context("creating data")?;

    let (files, dirs) = walk(&tree.root)?;
    let mut entries = vec![("clash-maid/".to_owned(), None)];
    for dir in dirs {
        entries.push((format!("{}/", zip_name(work, &dir)?), None));
    }
    for path in files {
        let data = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        entries.push((zip_name(work, &path)?, Some(data)));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let file = out.join(portable_name(VERSION, arch));
    let part = file.with_extension("part");
    fs::write(&part, crate::zip::zip(&entries, source_date_epoch()?)?)
        .with_context(|| format!("writing {}", part.display()))?;
    fs::rename(&part, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

/// 相对 `base`，用 `/` 分隔
fn zip_name(base: &Path, path: &Path) -> Result<String> {
    let relative = path.strip_prefix(base)?;
    let parts: Option<Vec<&str>> = relative.components().map(|part| part.as_os_str().to_str()).collect();
    Ok(parts.context("the file name is not UTF-8")?.join("/"))
}

pub fn setup_name(version: &str, arch: &str) -> String {
    format!("clash-maid_{version}_{}-setup.exe", windows_arch(arch))
}

pub fn portable_name(version: &str, arch: &str) -> String {
    format!("clash-maid_{version}_{}-portable.zip", windows_arch(arch))
}

pub fn dmg_name(version: &str, arch: &str) -> String {
    format!("clash-maid_{version}_{}.dmg", macos_arch(arch))
}

/// macOS 磁盘映像：内含 `Clash Maid.app` 和指向 `/Applications` 的符号链接，使用 ad-hoc 签名
fn dmg(root: &Path, inputs: &Inputs, arch: &str, work: &Path, out: &Path) -> Result<PathBuf> {
    let stage = work.join("stage");
    let app_dir = format!("{APP_NAME}.app");
    let tree = Tree { root: stage.clone() };
    tree.put(&format!("{app_dir}/Contents/Info.plist"), info_plist(VERSION), 0o644)?;
    tree.copy(&format!("{app_dir}/Contents/MacOS/clash-maid"), &inputs.app, 0o755)?;
    tree.copy(&format!("{app_dir}/Contents/MacOS/clash-maid-service"), &inputs.service, 0o755)?;
    for (name, path) in &inputs.cores {
        tree.copy(&format!("{app_dir}/Contents/MacOS/cores/{name}"), path, 0o755)?;
    }
    // `Contents/MacOS/` 下只能放已签名的可执行文件，纯文本标记放进 `Contents/Resources/`
    tree.put(
        &format!("{app_dir}/Contents/Resources/{INSTALL_KIND_FILE}"),
        format!("{}\n", InstallKind::Dmg.as_str()),
        0o644,
    )?;
    tree.put(&format!("{app_dir}/Contents/Resources/clash-maid.icns"), icon::icns(icon::APP_COLOR), 0o644)?;
    tree.copy(&format!("{app_dir}/Contents/Resources/LICENSE"), &root.join("LICENSE"), 0o644)?;
    tree.copy(&format!("{app_dir}/Contents/Resources/NOTICE"), &root.join(NOTICE), 0o644)?;
    tree.copy(
        &format!("{app_dir}/Contents/Resources/THIRD-PARTY-LICENSES.txt"),
        &root.join(crate::licenses::OUTPUT),
        0o644,
    )?;
    tree.copy(&format!("{app_dir}/Contents/Resources/mihomo-LICENSE"), &inputs.core_license, 0o644)?;
    tree.fix_dirs()?;
    tree.link("Applications", "/Applications")?;

    let app_path = stage.join(&app_dir);
    let macos_dir = app_path.join("Contents/MacOS");
    // 从内到外 ad-hoc 签名：Apple Silicon 要求 Mach-O 二进制至少带有 ad-hoc 签名
    for (name, _) in &inputs.cores {
        codesign(&macos_dir.join("cores").join(name))?;
    }
    codesign(&macos_dir.join("clash-maid-service"))?;
    codesign(&app_path)?;

    let name = dmg_name(VERSION, arch);
    let temp = work.join(&name);
    let status = Command::new("hdiutil")
        .args(["create", "-volname", APP_NAME, "-srcfolder"])
        .arg(&stage)
        .args(["-ov", "-format", "UDZO"])
        .arg(&temp)
        .status()
        .context("failed to run hdiutil; dmg packaging requires macOS")?;
    ensure!(status.success(), "hdiutil create failed ({status})");

    let file = out.join(&name);
    if file.exists() {
        fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
    }
    fs::rename(&temp, &file).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

fn codesign(path: &Path) -> Result<()> {
    let status = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(path)
        .status()
        .context("failed to run codesign")?;
    ensure!(status.success(), "codesign failed for {} ({status})", path.display());
    Ok(())
}

fn info_plist(version: &str) -> String {
    let bundle_version = version.split(['-', '+']).next().unwrap_or(version);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>CFBundleName</key>\n\
         \t<string>{APP_NAME}</string>\n\
         \t<key>CFBundleDisplayName</key>\n\
         \t<string>{APP_NAME}</string>\n\
         \t<key>CFBundleIdentifier</key>\n\
         \t<string>{APP_ID}</string>\n\
         \t<key>CFBundleVersion</key>\n\
         \t<string>{bundle_version}</string>\n\
         \t<key>CFBundleShortVersionString</key>\n\
         \t<string>{version}</string>\n\
         \t<key>CFBundleExecutable</key>\n\
         \t<string>clash-maid</string>\n\
         \t<key>CFBundleIconFile</key>\n\
         \t<string>clash-maid.icns</string>\n\
         \t<key>CFBundlePackageType</key>\n\
         \t<string>APPL</string>\n\
         \t<key>LSMinimumSystemVersion</key>\n\
         \t<string>12.0</string>\n\
         \t<key>NSHighResolutionCapable</key>\n\
         \t<true/>\n\
         \t<key>NSSupportsAutomaticGraphicsSwitching</key>\n\
         \t<true/>\n\
         \t<key>CFBundleURLTypes</key>\n\
         \t<array>\n\
         \t\t<dict>\n\
         \t\t\t<key>CFBundleURLName</key>\n\
         \t\t\t<string>{APP_ID}</string>\n\
         \t\t\t<key>CFBundleURLSchemes</key>\n\
         \t\t\t<array>\n\
         \t\t\t\t<string>clash-maid</string>\n\
         \t\t\t\t<string>clash</string>\n\
         \t\t\t</array>\n\
         \t\t</dict>\n\
         \t</array>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// macOS 发行包习惯的架构名
fn macos_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Windows 上习惯的架构名
fn windows_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Windows 的版本资源只有四段数字，去掉预发布部分
fn numeric_version(version: &str) -> String {
    let release = version.split(['-', '+']).next().unwrap_or(version);
    format!("{release}.0")
}

/// 可重现构建约定的时间戳，没有设置时用当前时间
fn source_date_epoch() -> Result<i64> {
    match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(value) => value.trim().parse().context("SOURCE_DATE_EPOCH is not a number"),
        Err(_) => Ok(jiff::Timestamp::now().as_second()),
    }
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().with_context(|| format!("{} is not UTF-8", path.display()))
}

/// deb 和 rpm 共有的文件：程序、`<install>`、systemd unit、桌面文件和 polkit 策略
fn package_files(root: &Path, tree: &Tree, inputs: &Inputs, kind: InstallKind) -> Result<()> {
    let linux = root.join(LINUX);
    let metainfo = metainfo(&linux)?;
    tree.copy("usr/bin/clash-maid", &inputs.app, 0o755)?;
    install_files(tree, PACKAGE_INSTALL_DIR, inputs, kind)?;
    let service = format!("/{PACKAGE_INSTALL_DIR}/clash-maid-service");
    tree.put("usr/lib/systemd/system/clash-maid-service.service", unit(root, &service)?, 0o644)?;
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
        cmd.arg(format!("-edebian/clash-maid/{binary}"));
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
        assert_eq!(rpm_name("0.2.0-alpha.1", "aarch64"), "clash-maid-0.2.0~alpha.1-1.aarch64.rpm");
    }

    #[test]
    fn windows_names_and_versions() {
        assert_eq!(setup_name("0.2.0-alpha.1", "x86_64"), "clash-maid_0.2.0-alpha.1_x64-setup.exe");
        assert_eq!(portable_name("0.1.0", "aarch64"), "clash-maid_0.1.0_arm64-portable.zip");
        assert_eq!(numeric_version("0.1.0"), "0.1.0.0");
        assert_eq!(numeric_version("0.2.0-alpha.1"), "0.2.0.0");
        assert_eq!(numeric_version("1.2.3+build.5"), "1.2.3.0");
    }

    #[test]
    fn macos_names_and_plist() {
        assert_eq!(dmg_name("0.2.0-alpha.1", "aarch64"), "clash-maid_0.2.0-alpha.1_arm64.dmg");
        assert_eq!(dmg_name("0.1.0", "x86_64"), "clash-maid_0.1.0_x64.dmg");
        let plist = info_plist("0.2.0-beta.1");
        assert!(plist.contains("<string>0.2.0</string>"), "{plist}");
        assert!(plist.contains("<string>0.2.0-beta.1</string>"), "{plist}");
        assert!(plist.contains(&format!("<string>{APP_ID}</string>")), "{plist}");
        assert!(plist.contains("<string>clash-maid</string>"), "{plist}");
        assert!(plist.contains("<string>clash</string>"), "{plist}");
    }

    #[test]
    fn wizard_bitmap_is_a_bottom_up_bmp() {
        let bmp = wizard_bitmap();
        assert_eq!(bmp.len(), 54 + 140 * 314 * 3);
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()) as usize, bmp.len());
        let pixel = |x: usize, y: usize| {
            let i = 54 + ((313 - y) * 140 + x) * 3;
            [bmp[i + 2], bmp[i + 1], bmp[i]]
        };
        assert_eq!(pixel(0, 0), [255, 255, 255]);
        // 图标上方的底色
        assert_eq!(pixel(70, 74), icon::APP_COLOR);
    }

    #[test]
    fn unit_points_at_the_package_binary() {
        let root = crate::workspace_root().unwrap();
        let text = unit(&root, "/usr/lib/clash-maid/clash-maid-service").unwrap();
        assert!(text.contains("\nExecStart=/usr/lib/clash-maid/clash-maid-service run\n"), "{text}");
        assert!(!text.contains("@BINARY@"));
    }

    #[test]
    fn tree_sets_modes_and_lists_files() {
        let dir = std::env::temp_dir().join(format!("cm-xtask-tree-{}", std::process::id()));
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
