//! 更新清单（docs/07-platform.md §9.1）：`cargo xtask release-manifest`。
//!
//! 汇总 `target/bundle/` 中本版本的产物，写出 `latest.json`。签名在 M5 加上，在那之前应用只读取其中的版本和说明，
//! 不使用下载地址。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

pub struct Options {
    /// 更新说明（Markdown）
    pub notes: Option<PathBuf>,
    /// 默认为 `target/bundle`
    pub dir: Option<PathBuf>,
    /// 默认为产物目录下的 `latest.json`
    pub out: Option<PathBuf>,
}

pub fn run(options: Options) -> Result<()> {
    let root = crate::workspace_root()?;
    let dir = options.dir.unwrap_or_else(|| root.join("target/bundle"));
    let notes = match &options.notes {
        Some(path) => fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
        None => String::new(),
    };
    let manifest = manifest(&dir, VERSION, notes.trim(), &pub_date()?)?;
    let out = options.out.unwrap_or_else(|| dir.join("latest.json"));
    fs::write(&out, format!("{}\n", serde_json::to_string_pretty(&manifest)?))
        .with_context(|| format!("writing {}", out.display()))?;
    println!("{}", out.display());
    let tags =
        if channel(VERSION) == "stable" { "the release and the updater-alpha tag" } else { "the updater-alpha tag" };
    eprintln!("upload it to {tags}; it is not signed yet, so the app only shows the version and the notes");
    Ok(())
}

/// 预发布版本只发到 Alpha 渠道
fn channel(version: &str) -> &'static str {
    if version.contains('-') { "alpha" } else { "stable" }
}

/// 清单中的键和产物的文件名，与 `bundle` 的命名一致；Windows arm64 在 M5 加上
fn artifacts(version: &str) -> Vec<(String, String)> {
    let deb = crate::bundle::package_version(version);
    let windows = [
        ("windows-x86_64-setup".to_owned(), crate::bundle::setup_name(version, "x86_64")),
        ("windows-x86_64-portable".to_owned(), crate::bundle::portable_name(version, "x86_64")),
    ];
    let macos = ["x86_64", "aarch64"]
        .into_iter()
        .map(|arch| (format!("macos-{arch}-dmg"), crate::bundle::dmg_name(version, arch)));
    [("x86_64", "amd64"), ("aarch64", "arm64")]
        .into_iter()
        .flat_map(|(arch, deb_arch)| {
            [
                (format!("linux-{arch}-appimage"), crate::bundle::appimage_name(version, arch)),
                (format!("linux-{arch}-deb"), format!("clash-maid_{deb}_{deb_arch}.deb")),
                (format!("linux-{arch}-rpm"), crate::bundle::rpm_name(version, arch)),
                (format!("linux-{arch}-tar"), format!("clash-maid_{version}_linux-{arch}.tar.gz")),
            ]
        })
        .chain(windows)
        .chain(macos)
        .collect()
}

fn manifest(dir: &Path, version: &str, notes: &str, pub_date: &str) -> Result<Value> {
    let mut found = Map::new();
    for (key, name) in artifacts(version) {
        // 从发布页下载的附件已经按 GitHub 的规则改了名字
        let asset = asset_name(&name);
        let Some(path) = [dir.join(&name), dir.join(&asset)].into_iter().find(|path| path.is_file()) else {
            continue;
        };
        let (sha256, size) = hash(&path)?;
        let url = format!("{REPOSITORY}/releases/download/v{version}/{asset}");
        found.insert(key, json!({ "url": url, "sha256": sha256, "size": size }));
    }
    ensure!(!found.is_empty(), "{} has no packages of {version}; run `cargo xtask bundle` first", dir.display());
    Ok(json!({
        "version": version,
        "channel": channel(version),
        "pub_date": pub_date,
        "notes": notes,
        "service_protocol": cm_service_ipc::PROTOCOL_VERSION,
        "artifacts": found,
    }))
}

/// GitHub 保存发布附件时把字母、数字和 `._+-` 以外的字符换成 `.`，例如 deb 版本号中的 `~`
fn asset_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || "._+-".contains(c) { c } else { '.' }).collect()
}

fn hash(path: &Path) -> Result<(String, u64)> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let size = io::copy(&mut file, &mut hasher).with_context(|| format!("reading {}", path.display()))?;
    Ok((hex::encode(hasher.finalize()), size))
}

/// 设置了 `SOURCE_DATE_EPOCH` 时用它，便于重复生成相同的清单
fn pub_date() -> Result<String> {
    let secs = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(epoch) => epoch.trim().parse().context("SOURCE_DATE_EPOCH is not a number")?,
        Err(_) => jiff::Timestamp::now().as_second(),
    };
    // 整秒，以 Z 结尾
    let time = jiff::Timestamp::from_second(secs).context("SOURCE_DATE_EPOCH is out of range")?;
    Ok(time.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_the_packages_of_this_version() {
        let dir = std::env::temp_dir().join(format!("cm-xtask-manifest-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("clash-maid_0.2.0~alpha.1_amd64.deb"), "deb").unwrap();
        fs::write(dir.join("clash-maid_0.2.0-alpha.1_linux-aarch64.tar.gz"), "tar!").unwrap();
        fs::write(dir.join("clash-maid_0.2.0-alpha.1_x86_64.AppImage"), "image").unwrap();
        // 发布页上的名字
        fs::write(dir.join("clash-maid-0.2.0.alpha.1-1.aarch64.rpm"), "rpm").unwrap();
        fs::write(dir.join("clash-maid_0.2.0-alpha.1_x64-setup.exe"), "setup").unwrap();
        fs::write(dir.join("clash-maid_0.2.0-alpha.1_arm64.dmg"), "dmg").unwrap();
        // 其他版本的不算
        fs::write(dir.join("clash-maid_0.1.0_amd64.deb"), "old").unwrap();

        let m = manifest(&dir, "0.2.0-alpha.1", "## 新功能", "2027-03-01T08:00:00Z").unwrap();
        assert_eq!(m["version"], "0.2.0-alpha.1");
        assert_eq!(m["channel"], "alpha");
        assert_eq!(m["pub_date"], "2027-03-01T08:00:00Z");
        assert_eq!(m["notes"], "## 新功能");
        assert_eq!(m["service_protocol"], cm_service_ipc::PROTOCOL_VERSION);
        let artifacts = m["artifacts"].as_object().unwrap();
        let keys = [
            "linux-x86_64-appimage",
            "linux-x86_64-deb",
            "linux-aarch64-rpm",
            "linux-aarch64-tar",
            "windows-x86_64-setup",
            "macos-aarch64-dmg",
        ];
        assert_eq!(artifacts.keys().collect::<Vec<_>>(), keys);
        let deb = &artifacts["linux-x86_64-deb"];
        let url = format!("{REPOSITORY}/releases/download/v0.2.0-alpha.1/clash-maid_0.2.0.alpha.1_amd64.deb");
        assert_eq!(deb["url"], url);
        assert_eq!(deb["sha256"], hex::encode(Sha256::digest(b"deb")));
        let url = format!("{REPOSITORY}/releases/download/v0.2.0-alpha.1/clash-maid_0.2.0-alpha.1_x86_64.AppImage");
        assert_eq!(artifacts["linux-x86_64-appimage"]["url"], url);
        let url = format!("{REPOSITORY}/releases/download/v0.2.0-alpha.1/clash-maid-0.2.0.alpha.1-1.aarch64.rpm");
        assert_eq!(artifacts["linux-aarch64-rpm"]["url"], url);
        let url = format!("{REPOSITORY}/releases/download/v0.2.0-alpha.1/clash-maid_0.2.0-alpha.1_x64-setup.exe");
        assert_eq!(artifacts["windows-x86_64-setup"]["url"], url);
        let url = format!("{REPOSITORY}/releases/download/v0.2.0-alpha.1/clash-maid_0.2.0-alpha.1_arm64.dmg");
        assert_eq!(artifacts["macos-aarch64-dmg"]["url"], url);
        assert_eq!((deb["size"].as_u64(), artifacts["linux-aarch64-tar"]["size"].as_u64()), (Some(3), Some(4)));

        assert_eq!(channel("0.2.0"), "stable");
        assert!(manifest(&dir, "0.3.0", "", "").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
