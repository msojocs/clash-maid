//! 崩溃现场（docs/07-platform.md §8.4）：panic 时把 backtrace 写到 `logs/panic-<时间>.log`，下次启动时提示用户

use std::backtrace::Backtrace;
use std::fmt::Display;
use std::fs;
use std::io::{self, Write as _};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use jiff::ZonedDateTime;

use crate::logging::open_append;

const PREFIX: &str = "panic-";
/// 一次运行最多记录几次，避免循环里的 panic 写满磁盘
const MAX_RECORDS: u32 = 5;

static RECORDS: AtomicU32 = AtomicU32::new(0);

/// 安装 panic hook：先写崩溃记录，再交给原来的 hook（输出到 stderr）。`app` 是名字和版本
pub fn install_hook(logs_dir: PathBuf, app: String) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if RECORDS.fetch_add(1, Ordering::Relaxed) < MAX_RECORDS {
            record(&logs_dir, &app, info);
        }
        previous(info);
    }));
}

fn record(logs_dir: &Path, app: &str, info: &PanicHookInfo) {
    let thread = std::thread::current();
    let message = info.payload_as_str().unwrap_or("Box<dyn Any>");
    let location = info.location().map(ToString::to_string).unwrap_or_default();
    let backtrace = Backtrace::force_capture();
    let now = ZonedDateTime::now();
    let text = format(app, &now, thread.name().unwrap_or("<unnamed>"), &location, message, &backtrace);
    // 先落盘：进程可能马上结束，app.log 来不及写
    match save(logs_dir, &now, &text) {
        Ok(path) => tracing::error!(path = %path.display(), "panicked at {location}: {message}"),
        Err(e) => tracing::error!("panicked at {location}: {message} (cannot save the backtrace: {e})"),
    }
}

fn format(
    app: &str,
    now: &ZonedDateTime,
    thread: &str,
    location: &str,
    message: &str,
    backtrace: &dyn Display,
) -> String {
    let os = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    let time = now.strftime("%Y-%m-%d %H:%M:%S%.3f %:z");
    format!("{app} ({os})\ntime: {time}\nthread '{thread}' panicked at {location}:\n{message}\n\n{backtrace}\n\n")
}

/// 同一秒内的多次 panic 写进同一个文件
fn save(logs_dir: &Path, now: &ZonedDateTime, text: &str) -> io::Result<PathBuf> {
    let path = logs_dir.join(format!("{PREFIX}{}.log", now.strftime("%Y%m%d-%H%M%S")));
    open_append(&path)?.write_all(text.as_bytes())?;
    Ok(path)
}

/// 日志目录中的崩溃记录，新的在前
pub fn logs(logs_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(logs_dir) else { return Vec::new() };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(is_record))
        .collect();
    // 文件名里的时间按字典序就是时间顺序
    logs.sort_unstable_by(|a, b| b.cmp(a));
    logs
}

/// 比 `reported`（上次提示过的最新一份的文件名）新的崩溃记录，新的在前
pub fn unreported(logs_dir: &Path, reported: Option<&str>) -> Vec<PathBuf> {
    let mut logs = logs(logs_dir);
    if let Some(reported) = reported {
        logs.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n > reported));
    }
    logs
}

fn is_record(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(".log")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_records() {
        let dir = tempfile::tempdir().unwrap();
        let at: jiff::Timestamp = "2026-12-03T10:20:30.5+08:00".parse().unwrap();
        let now = at.to_zoned_datetime(jiff::tz::TimeZone::system());
        let text = format("clash-master 1.2.3", &now, "main", "src/main.rs:1:2", "boom", &"   0: main");
        assert!(text.starts_with("clash-master 1.2.3 ("), "{text}");
        assert!(text.contains("\nthread 'main' panicked at src/main.rs:1:2:\nboom\n\n   0: main\n"), "{text}");
        let path = save(dir.path(), &now, "first\n").unwrap();
        assert_eq!(save(dir.path(), &now, "second\n").unwrap(), path);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("panic-20261203-") && name.ends_with(".log"), "{name}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn finds_unreported_records() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["panic-20261201-100000.log", "panic-20261202-100000.log", "app.log", "panic-x.txt"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let names = |logs: Vec<PathBuf>| -> Vec<String> {
            logs.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
        };
        assert_eq!(names(logs(dir.path())), ["panic-20261202-100000.log", "panic-20261201-100000.log"]);
        assert_eq!(names(unreported(dir.path(), None)).len(), 2);
        assert_eq!(names(unreported(dir.path(), Some("panic-20261201-100000.log"))), ["panic-20261202-100000.log"]);
        assert!(unreported(dir.path(), Some("panic-20261202-100000.log")).is_empty());
        assert!(logs(&dir.path().join("missing")).is_empty());
    }
}
