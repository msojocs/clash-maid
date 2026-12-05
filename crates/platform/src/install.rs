//! 安装方式与安装目录（docs/07-platform.md §9.3、§10）

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

/// 打包时写进安装目录的标记文件，内容是 [`InstallKind::as_str`]
pub const INSTALL_KIND_FILE: &str = "install-kind";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallKind {
    Nsis,
    Portable,
    Deb,
    Rpm,
    Tar,
    /// 发行版仓库、AUR
    Distro,
    AppImage,
    /// macOS `.dmg` 里的 `.app` 应用包
    Dmg,
    /// 没有标记：开发构建或者手工复制
    #[default]
    Unknown,
}

impl InstallKind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "nsis" => Self::Nsis,
            "portable" => Self::Portable,
            "deb" => Self::Deb,
            "rpm" => Self::Rpm,
            "tar" => Self::Tar,
            "distro" => Self::Distro,
            "appimage" => Self::AppImage,
            "dmg" => Self::Dmg,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nsis => "nsis",
            Self::Portable => "portable",
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Tar => "tar",
            Self::Distro => "distro",
            Self::AppImage => "appimage",
            Self::Dmg => "dmg",
            Self::Unknown => "unknown",
        }
    }

    /// 由系统的包管理器或应用包安装：桌面文件/Info.plist、URL scheme 和图标已经就位，应用不需要自己登记
    pub fn is_packaged(self) -> bool {
        matches!(self, Self::Deb | Self::Rpm | Self::Distro | Self::Dmg)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub kind: InstallKind,
    /// `<install>`：内置内核（`cores/`）和服务程序所在的目录
    pub dir: PathBuf,
    /// 当前的可执行文件
    pub exe: PathBuf,
    /// 开机自启、URL scheme 登记的程序。AppImage 是 `$APPIMAGE`，而不是挂载后的临时路径
    pub launcher: PathBuf,
}

impl Install {
    pub fn detect() -> io::Result<Self> {
        let exe = env::current_exe()?;
        Ok(Self::detect_from(&exe, env::var_os("APPIMAGE"), env::var_os("APPDIR")))
    }

    fn detect_from(exe: &Path, appimage: Option<OsString>, appdir: Option<OsString>) -> Self {
        let exe_dir = exe.parent().unwrap_or(Path::new("."));
        let dir = install_dir(exe_dir);
        // AppImage 的运行时设置这两个变量。只认挂载目录里的程序，从 AppImage 启动的其他程序也会继承它们
        if let (Some(image), Some(appdir)) = (appimage, appdir)
            && !appdir.is_empty()
            && exe.starts_with(&appdir)
        {
            return Self { kind: InstallKind::AppImage, dir, exe: exe.to_path_buf(), launcher: image.into() };
        }
        let kind = read_install_kind(&dir)
            .or_else(|| macos_resources_dir(exe_dir).and_then(|res| read_install_kind(&res)))
            .unwrap_or(InstallKind::Unknown);
        Self { kind, dir, exe: exe.to_path_buf(), launcher: exe.to_path_buf() }
    }
}

fn read_install_kind(dir: &Path) -> Option<InstallKind> {
    fs::read_to_string(dir.join(INSTALL_KIND_FILE)).ok().and_then(|s| InstallKind::parse(&s))
}

/// macOS `.app` 包把纯文本的 `install-kind` 放在 `Contents/Resources/`，避免 `codesign` 拒绝未签名的非代码文件
fn macos_resources_dir(exe_dir: &Path) -> Option<PathBuf> {
    if exe_dir.file_name().is_some_and(|n| n == "MacOS")
        && let Some(contents) = exe_dir.parent()
        && contents.file_name().is_some_and(|n| n == "Contents")
    {
        return Some(contents.join("Resources"));
    }
    None
}

/// Linux 软件包（以及 AppImage 内部）的布局是 `<prefix>/bin/clash-maid` 加 `<prefix>/lib/clash-maid/`；
/// 其他情况下就是可执行文件所在的目录
fn install_dir(exe_dir: &Path) -> PathBuf {
    if exe_dir.file_name().is_some_and(|n| n == "bin")
        && let Some(prefix) = exe_dir.parent()
    {
        let lib = prefix.join("lib").join("clash-maid");
        if lib.is_dir() {
            return lib;
        }
    }
    exe_dir.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip() {
        for kind in [
            InstallKind::Nsis,
            InstallKind::Portable,
            InstallKind::Deb,
            InstallKind::Rpm,
            InstallKind::Tar,
            InstallKind::Distro,
            InstallKind::AppImage,
            InstallKind::Dmg,
        ] {
            assert_eq!(InstallKind::parse(&format!("{}\n", kind.as_str())), Some(kind));
        }
        assert_eq!(InstallKind::parse("unknown"), None);
    }

    #[test]
    fn package_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().join("usr");
        let lib = prefix.join("lib").join("clash-maid");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join(INSTALL_KIND_FILE), "deb\n").unwrap();
        let exe = prefix.join("bin").join("clash-maid");

        let install = Install::detect_from(&exe, None, None);
        assert_eq!(install.kind, InstallKind::Deb);
        assert_eq!(install.dir, lib);
        assert_eq!(install.launcher, exe);
    }

    #[test]
    fn portable_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("clash-maid.exe");
        fs::write(tmp.path().join(INSTALL_KIND_FILE), "portable").unwrap();
        let install = Install::detect_from(&exe, None, None);
        assert_eq!(install.kind, InstallKind::Portable);
        assert_eq!(install.dir, tmp.path());

        // 没有标记
        fs::remove_file(tmp.path().join(INSTALL_KIND_FILE)).unwrap();
        assert_eq!(Install::detect_from(&exe, None, None).kind, InstallKind::Unknown);
    }

    #[test]
    fn macos_app_bundle_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let contents = tmp.path().join("Clash Maid.app").join("Contents");
        let macos = contents.join("MacOS");
        let resources = contents.join("Resources");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        fs::write(resources.join(INSTALL_KIND_FILE), "dmg\n").unwrap();
        let exe = macos.join("clash-maid");

        let install = Install::detect_from(&exe, None, None);
        assert_eq!(install.kind, InstallKind::Dmg);
        assert_eq!(install.dir, macos);
        assert_eq!(install.launcher, exe);
    }

    #[test]
    fn appimage_needs_both_variables() {
        let mount = Path::new("/tmp/.mount_abc");
        let exe = mount.join("usr/bin/clash-maid");
        let image = Some(OsString::from("/home/u/Apps/clash-maid.AppImage"));

        let install = Install::detect_from(&exe, image.clone(), Some(mount.into()));
        assert_eq!(install.kind, InstallKind::AppImage);
        assert_eq!(install.launcher, Path::new("/home/u/Apps/clash-maid.AppImage"));
        assert_eq!(install.exe, exe);

        // 从别的 AppImage 启动，继承了它的变量
        let install = Install::detect_from(Path::new("/opt/clash-maid/clash-maid"), image, Some(mount.into()));
        assert_eq!(install.kind, InstallKind::Unknown);
        assert_eq!(install.launcher, Path::new("/opt/clash-maid/clash-maid"));
    }
}
