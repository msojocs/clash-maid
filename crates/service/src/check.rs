//! 运行时配置的校验：`mihomo -t`。服务自己校验，不信任客户端的校验结果（docs/03-service.md §8）

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// 错误详情最多保留的行数
const MAX_DETAIL_LINES: usize = 20;

pub enum CheckError {
    /// 配置无效，附 mihomo 给出的原因
    Invalid(String),
    /// 内核无法运行
    Spawn(String),
}

/// 在 `home` 中校验 `config`
pub async fn check(binary: &Path, home: &Path, config: &Path) -> Result<(), CheckError> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("-t")
        .arg("-d")
        .arg(home)
        .arg("-f")
        .arg(config)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::process::harden(&mut cmd);
    let run = async { crate::process::spawn(&mut cmd).await?.wait_with_output().await };
    let output = tokio::time::timeout(CHECK_TIMEOUT, run)
        .await
        .map_err(|_| CheckError::Invalid("config validation timed out".into()))?
        .map_err(|e| CheckError::Spawn(format!("cannot run {}: {e}", binary.display())))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    check_output(output.status.success(), &text).map_err(CheckError::Invalid)
}

/// 退出码非 0，或者输出中有 `level=fatal` / `Parse config error`，都视为无效。
/// 失败时返回错误行的 `msg` 内容；找不到时返回输出的最后几行。
fn check_output(success: bool, output: &str) -> Result<(), String> {
    if success && !output.contains("level=fatal") && !output.contains("Parse config error") {
        return Ok(());
    }
    let mut lines: Vec<String> = output
        .lines()
        .filter(|l| l.contains("level=fatal") || l.contains("level=error"))
        .filter_map(msg_field)
        .collect();
    if lines.is_empty() {
        let all: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        lines = all[all.len().saturating_sub(5)..].iter().map(|l| (*l).to_owned()).collect();
    }
    lines.truncate(MAX_DETAIL_LINES);
    if lines.is_empty() {
        return Err("mihomo rejected the configuration".into());
    }
    Err(lines.join("\n"))
}

/// logrus 文本格式的 `msg=` 字段：带引号时按转义规则取到结束引号，否则取到下一个空格
fn msg_field(line: &str) -> Option<String> {
    let value = &line[line.find("msg=")? + 4..];
    let Some(quoted) = value.strip_prefix('"') else {
        return value.split_whitespace().next().map(str::to_owned);
    };
    let mut out = String::new();
    let mut escaped = false;
    for c in quoted.chars() {
        if escaped {
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                c => c,
            });
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            break;
        } else {
            out.push(c);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mihomo_output() {
        assert_eq!(check_output(true, "configuration file /h/check.yaml test is successful\n"), Ok(()));

        let line = r#"time="2026-12-03T10:00:00+08:00" level=fatal msg="Parse config error: rule \"x\"\tbad""#;
        assert_eq!(check_output(true, line), Err("Parse config error: rule \"x\"\tbad".into()));

        let lines = "level=warning msg=ignored\nlevel=error msg=first\nlevel=error msg=\"second one\"\n";
        assert_eq!(check_output(false, lines), Err("first\nsecond one".into()));

        let plain = "1\n2\n\n3\n4\n5\n6\n";
        assert_eq!(check_output(false, plain), Err("2\n3\n4\n5\n6".into()));
        assert_eq!(check_output(false, " \n"), Err("mihomo rejected the configuration".into()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_the_core() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let core = dir.path().join("mihomo");
        // `-t -d <home> -f <config>`：配置中有 bad 时失败
        std::fs::write(
            &core,
            "#!/bin/sh\n[ \"$1\" = -t ] || exit 9\nif grep -q bad \"$5\"; then echo 'level=fatal msg=\"no good\"'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&core, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.path().join("check.yaml");
        std::fs::write(&config, "mode: rule\n").unwrap();
        assert!(check(&core, dir.path(), &config).await.is_ok());
        std::fs::write(&config, "bad: 1\n").unwrap();
        assert!(matches!(check(&core, dir.path(), &config).await, Err(CheckError::Invalid(m)) if m == "no good"));
        assert!(matches!(check(&dir.path().join("none"), dir.path(), &config).await, Err(CheckError::Spawn(_))));
    }
}
