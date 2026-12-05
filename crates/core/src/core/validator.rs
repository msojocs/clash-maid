//! 运行时配置的校验：`mihomo -t`（docs/02-core.md §4）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::locator::CoreBinary;
use crate::error::{CoreError, ErrorKind, Result};

const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const CACHE_SIZE: usize = 16;
/// 校验结果受 geo 数据影响（规则里的 GEOIP / GEOSITE）
const GEO_FILES: &[&str] = &["Country.mmdb", "geoip.metadb", "ASN.mmdb", "GeoIP.dat", "GeoSite.dat"];
/// 错误详情最多保留的行数
const MAX_DETAIL_LINES: usize = 20;

pub struct Validator {
    home: PathBuf,
    check_file: PathBuf,
    /// check.yaml 只有一份，校验串行执行
    running: tokio::sync::Mutex<()>,
    /// 最近的确定结果（指纹, 错误信息）；超时、无法启动等不确定的结果不缓存
    cache: Mutex<VecDeque<(String, Result<(), String>)>>,
}

impl Validator {
    pub fn new(home: PathBuf, check_file: PathBuf) -> Self {
        Self { home, check_file, running: tokio::sync::Mutex::new(()), cache: Mutex::new(VecDeque::new()) }
    }

    pub async fn check(&self, core: &CoreBinary, yaml: &str) -> Result<()> {
        let key = self.fingerprint(core, yaml);
        let _guard = self.running.lock().await;
        if let Some(result) = self.cached(&key) {
            return result.map_err(invalid);
        }

        let file = self.check_file.clone();
        let data = yaml.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || cm_config::fs::write_atomic(&file, &data, false)).await??;

        let mut cmd = Command::new(&core.path);
        cmd.arg("-t")
            .arg("-d")
            .arg(&self.home)
            .arg("-f")
            .arg(&self.check_file)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cm_platform::process::harden_sidecar(&mut cmd);
        let run = async { cm_platform::process::spawn(&mut cmd).await?.wait_with_output().await };
        let output = tokio::time::timeout(CHECK_TIMEOUT, run).await;
        let _ = cm_config::fs::remove_if_exists(&self.check_file);
        let output = output
            .map_err(|_| CoreError::new(ErrorKind::ConfigInvalid, "config validation timed out"))?
            .map_err(|e| {
                CoreError::with_source(
                    ErrorKind::CoreStartFailed,
                    format!("cannot run {}: {e}", core.path.display()),
                    e,
                )
            })?;

        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        let result = check_output(output.status.success(), &text);
        let mut cache = self.cache.lock();
        if cache.len() >= CACHE_SIZE {
            cache.pop_front();
        }
        cache.push_back((key, result.clone()));
        result.map_err(invalid)
    }

    fn cached(&self, key: &str) -> Option<Result<(), String>> {
        self.cache.lock().iter().find(|(k, _)| k == key).map(|(_, r)| r.clone())
    }

    fn fingerprint(&self, core: &CoreBinary, yaml: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(yaml.as_bytes());
        hasher.update([0]);
        hasher.update(core.path.as_os_str().as_encoded_bytes());
        hasher.update(format!("{:?}", core.mtime).as_bytes());
        for name in GEO_FILES {
            hasher.update(format!("{name}:{:?}", mtime(&self.home.join(name))).as_bytes());
        }
        hex::encode(hasher.finalize())
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn invalid(message: String) -> CoreError {
    CoreError::new(ErrorKind::ConfigInvalid, message)
}

/// 退出码非 0，或者输出中有 `level=fatal` / `Parse config error`，都视为无效。
/// 失败时返回错误行的 `msg` 内容；找不到时返回输出的最后几行。
pub fn check_output(success: bool, output: &str) -> Result<(), String> {
    let fatal = output.contains("level=fatal") || output.contains("Parse config error");
    if success && !fatal {
        return Ok(());
    }
    let messages: Vec<String> = output
        .lines()
        .filter(|l| l.contains("level=fatal") || l.contains("level=error"))
        .filter_map(extract_msg)
        .collect();
    let lines: Vec<String> = if messages.is_empty() {
        let all: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        all[all.len().saturating_sub(5)..].iter().map(|l| (*l).to_owned()).collect()
    } else {
        messages
    };
    let mut detail = lines.into_iter().take(MAX_DETAIL_LINES).collect::<Vec<_>>().join("\n");
    if detail.is_empty() {
        detail = "mihomo rejected the configuration".to_owned();
    }
    Err(detail)
}

/// logrus 文本格式：`msg="…"`，值中的引号和反斜杠被转义；没有引号时取到下一个空格
fn extract_msg(line: &str) -> Option<String> {
    let start = line.find("msg=")? + 4;
    let rest = &line[start..];
    let Some(quoted) = rest.strip_prefix('"') else {
        return rest.split_whitespace().next().map(str::to_owned);
    };
    let mut out = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            },
            '"' => break,
            c => out.push(c),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_checks() {
        assert_eq!(check_output(true, "configuration file /x/check.yaml test is successful\n"), Ok(()));

        let fatal =
            r#"time="2025-01-01T00:00:00Z" level=fatal msg="Parse config error: proxy group[0]: \"x\" not found""#;
        assert_eq!(check_output(true, fatal), Err(r#"Parse config error: proxy group[0]: "x" not found"#.to_owned()));

        let error = "time=\"t\" level=info msg=\"Start initial configuration in progress\"\n\
                     time=\"t\" level=error msg=rules[3]\n\
                     configuration file /x/check.yaml test failed\n";
        assert_eq!(check_output(false, error), Err("rules[3]".to_owned()));

        assert_eq!(check_output(false, "a\nb\n\nc\nd\ne\nf\n"), Err("b\nc\nd\ne\nf".to_owned()));
        assert_eq!(check_output(false, ""), Err("mihomo rejected the configuration".to_owned()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn caches_results() {
        use std::os::unix::fs::PermissionsExt;

        use super::super::locator::CoreSource;

        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("count");
        let script = tmp.path().join("mihomo");
        // 配置中含有 bad 时失败；每次运行在 counter 中追加一行
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho run >> '{}'\nif grep -q bad \"$5\"; then echo 'level=fatal msg=\"Parse config error: bad\"'; exit 1; fi\n",
                counter.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let core = CoreBinary {
            path: script,
            version: "v1.0.0".into(),
            source: CoreSource::Bundled,
            mtime: mtime(tmp.path()),
        };
        let v = Validator::new(tmp.path().to_owned(), tmp.path().join("check.yaml"));
        let runs = || std::fs::read_to_string(&counter).unwrap_or_default().lines().count();

        v.check(&core, "mode: rule\n").await.unwrap();
        v.check(&core, "mode: rule\n").await.unwrap();
        assert_eq!(runs(), 1);
        let e = v.check(&core, "bad: 1\n").await.unwrap_err();
        assert_eq!((e.kind, e.detail.as_str()), (ErrorKind::ConfigInvalid, "Parse config error: bad"));
        assert!(v.check(&core, "bad: 1\n").await.is_err());
        assert_eq!(runs(), 2);
        assert!(!tmp.path().join("check.yaml").exists());
    }
}
