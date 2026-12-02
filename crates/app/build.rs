//! 从 Cargo.lock 读出 gpui-kit 的版本，供“关于”页显示

use std::path::Path;

fn main() {
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let version = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|text| package_version(&text, "gpui-kit"))
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=GPUI_KIT_VERSION={version}");
}

fn package_version(lock: &str, name: &str) -> Option<String> {
    let entry = format!("name = \"{name}\"\n");
    let rest = &lock[lock.find(&entry)? + entry.len()..];
    let version = rest.lines().next()?.strip_prefix("version = \"")?.strip_suffix('"')?;
    Some(version.to_owned())
}
