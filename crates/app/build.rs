//! 从 Cargo.lock 读出 gpui-kit 的版本，供“关于”页显示；目标是 Windows 时把图标和版本信息嵌入 exe

use std::path::{Path, PathBuf};

// 与运行时共用图标的画法，这里只用到 ICO
#[allow(dead_code)]
#[path = "../platform/src/icon.rs"]
mod icon;

fn main() {
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let version = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|text| package_version(&text, "gpui-kit"))
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=GPUI_KIT_VERSION={version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources();
    }
}

fn package_version(lock: &str, name: &str) -> Option<String> {
    let entry = format!("name = \"{name}\"\n");
    let rest = &lock[lock.find(&entry)? + entry.len()..];
    let version = rest.lines().next()?.strip_prefix("version = \"")?.strip_suffix('"')?;
    Some(version.to_owned())
}

/// gpui 从 ID 为 1 的图标资源加载窗口和任务栏图标，资源管理器也显示第一个图标；任务管理器显示版本信息中的
/// FileDescription。清单由 gpui 嵌入（Common Controls 6、asInvoker、Per-Monitor V2 DPI）
fn windows_resources() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let ico = icon::ico(icon::APP_COLOR, &[16, 20, 24, 32, 40, 48, 64, 256]);
    std::fs::write(out.join("clash-master.ico"), ico).expect("writing the icon");

    let version = env!("CARGO_PKG_VERSION");
    let numeric = [env!("CARGO_PKG_VERSION_MAJOR"), env!("CARGO_PKG_VERSION_MINOR"), env!("CARGO_PKG_VERSION_PATCH")]
        .join(",")
        + ",0";
    // VS_FF_PRERELEASE
    let flags = if version.contains('-') { "0x2" } else { "0x0" };
    // 不引用 windows.h，常量直接写数值：VOS_NT_WINDOWS32、VFT_APP；英语（美国）、Unicode
    let rc = format!(
        r#"1 ICON "clash-master.ico"

1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK 0x3f
FILEFLAGS {flags}
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "Clash Master"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "clash-master"
            VALUE "LegalCopyright", "Copyright (C) 2026 The clash-master contributors, GPL-3.0-only"
            VALUE "OriginalFilename", "clash-master.exe"
            VALUE "ProductName", "Clash Master"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    let rc_file = out.join("clash-master.rc");
    std::fs::write(&rc_file, rc).expect("writing the resource script");
    // 图标按 OUT_DIR 查找，embed-resource 会把它加入搜索路径
    embed_resource::compile(&rc_file, embed_resource::NONE).manifest_required().expect("compiling the resources");
}
