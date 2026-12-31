//! `cargo xtask set-version`：改写工作区版本，供发布前升版本和 main 分支的预览版构建使用
//!
//! 只改工作区里的文件，不联网：`Cargo.toml` 的 `[workspace.package]`、`Cargo.lock` 中工作区 crate 的版本
//! （`bundle` 用 `--locked` 构建）、`fuzz/Cargo.lock` 中工作区 crate 的版本
//! （CI 用 `--locked` 检查），以及 metainfo 中该版本的 `<release>`（`bundle` 会检查）

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use cm_platform::APP_ID;

pub fn run(version: &str) -> Result<()> {
    ensure!(valid(version), "{version} is not a semantic version like 0.2.0-alpha.1.5");
    let root = crate::workspace_root()?;
    let date = release_date()?;

    let (manifest, old) = workspace_version(&read(&root.join("Cargo.toml"))?, version)?;
    if old == version {
        println!("the version is already {version}");
    }
    fs::write(root.join("Cargo.toml"), manifest)?;
    for lock in ["Cargo.lock", "fuzz/Cargo.lock"] {
        let lock = root.join(lock);
        fs::write(&lock, lock_versions(&read(&lock)?, &old, version))?;
    }
    let metainfo = root.join("packaging/linux").join(format!("{APP_ID}.metainfo.xml"));
    fs::write(&metainfo, add_release(&read(&metainfo)?, version, &date)?)?;
    println!("version {old} -> {version}");
    Ok(())
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

/// 主版本、次版本、修订号，可选的预发布部分；不接受构建元数据，它会拼进发布页的链接
fn valid(version: &str) -> bool {
    let (release, pre) = match version.split_once('-') {
        Some((release, pre)) => (release, Some(pre)),
        None => (version, None),
    };
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = release.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| numeric(part))
        && pre.is_none_or(|pre| {
            pre.split('.').all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        })
}

/// metainfo 的日期，与 `bundle` 一样取 `SOURCE_DATE_EPOCH`（UTC）
fn release_date() -> Result<String> {
    let secs = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(epoch) => epoch.trim().parse().context("SOURCE_DATE_EPOCH is not a number")?,
        Err(_) => jiff::Timestamp::now().as_second(),
    };
    let time = jiff::Timestamp::from_second(secs).context("SOURCE_DATE_EPOCH is out of range")?;
    Ok(time.strftime("%Y-%m-%d").to_string())
}

/// 改写 `[workspace.package]` 中的 `version`，返回新内容和原来的版本
fn workspace_version(manifest: &str, version: &str) -> Result<(String, String)> {
    let mut section = "";
    let mut old = None;
    let mut out = String::with_capacity(manifest.len());
    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed;
        } else if section == "[workspace.package]"
            && old.is_none()
            && let Some(value) = trimmed.strip_prefix("version = \"").and_then(|rest| rest.strip_suffix('"'))
        {
            old = Some(value.to_owned());
            out.push_str(&format!("version = \"{version}\"{}", &line[line.trim_end().len()..]));
            continue;
        }
        out.push_str(line);
    }
    let old = old.context("Cargo.toml has no version in [workspace.package]")?;
    Ok((out, old))
}

/// 改写 `Cargo.lock` 中工作区 crate 的版本：没有 `source` 的包就是路径依赖，也就是工作区成员
fn lock_versions(lock: &str, old: &str, version: &str) -> String {
    let mut out = String::with_capacity(lock.len());
    for (i, block) in lock.split("\n[[package]]\n").enumerate() {
        if i > 0 {
            out.push_str("\n[[package]]\n");
        }
        let local = i > 0 && !block.lines().any(|line| line.starts_with("source = "));
        if local {
            out.push_str(&block.replacen(
                &format!("\nversion = \"{old}\"\n"),
                &format!("\nversion = \"{version}\"\n"),
                1,
            ));
        } else {
            out.push_str(block);
        }
    }
    out
}

/// 在 `<releases>` 的开头加上该版本的 `<release>`，已经有时不变
fn add_release(metainfo: &str, version: &str, date: &str) -> Result<String> {
    if metainfo.contains(&format!("<release version=\"{version}\"")) {
        return Ok(metainfo.to_owned());
    }
    let start = metainfo.find("<releases>\n").context("the metainfo has no <releases>")? + "<releases>\n".len();
    let kind = if version.contains('-') { " type=\"development\"" } else { "" };
    let mut out = metainfo.to_owned();
    out.insert_str(start, &format!("    <release version=\"{version}\" date=\"{date}\"{kind}/>\n"));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_checked() {
        assert!(valid("0.2.0"));
        assert!(valid("0.2.0-alpha.1.57"));
        assert!(!valid("0.2"));
        assert!(!valid("0.2.0-"));
        assert!(!valid("0.2.0-alpha..1"));
        assert!(!valid("0.2.0+build.5"));
        assert!(!valid("v0.2.0"));
    }

    #[test]
    fn workspace_version_is_rewritten() {
        let manifest = "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.2.0-alpha.1\"\nedition = \"2024\"\n\n[workspace.dependencies]\nfoo = { version = \"1\" }\n";
        let (out, old) = workspace_version(manifest, "0.2.0-alpha.1.5").unwrap();
        assert_eq!(old, "0.2.0-alpha.1");
        assert_eq!(out, manifest.replace("0.2.0-alpha.1", "0.2.0-alpha.1.5"));
        assert!(workspace_version("[package]\nversion = \"1.0.0\"\n", "1.0.1").is_err());
    }

    #[test]
    fn only_workspace_crates_change_in_the_lock() {
        let lock = "version = 4\n\n[[package]]\nname = \"cm-core\"\nversion = \"0.2.0-alpha.1\"\ndependencies = [\n \"serde\",\n]\n\n[[package]]\nname = \"other\"\nversion = \"0.2.0-alpha.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
        let out = lock_versions(lock, "0.2.0-alpha.1", "0.2.0-alpha.1.5");
        assert_eq!(out, lock.replacen("\"0.2.0-alpha.1\"", "\"0.2.0-alpha.1.5\"", 1));
    }

    #[test]
    fn releases_are_added_once() {
        let metainfo = "  <releases>\n    <release version=\"0.1.0\" date=\"2026-12-05\"/>\n  </releases>\n";
        let out = add_release(metainfo, "0.2.0-alpha.1.5", "2026-12-18").unwrap();
        assert_eq!(
            out,
            "  <releases>\n    <release version=\"0.2.0-alpha.1.5\" date=\"2026-12-18\" type=\"development\"/>\n    <release version=\"0.1.0\" date=\"2026-12-05\"/>\n  </releases>\n"
        );
        assert_eq!(add_release(&out, "0.2.0-alpha.1.5", "2026-12-19").unwrap(), out);
    }
}
