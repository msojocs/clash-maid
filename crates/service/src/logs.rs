//! 内核输出：内存里保留最近的行供 `GetCoreLogs` 增量读取，同时追加到 `core.log`（超过大小上限时轮转一次）

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cm_service_ipc::LogLine;

const CAPACITY: usize = 2000;
const MAX_LINE: usize = 4096;
const MAX_FILE: u64 = 4 << 20;
/// 一次 `GetCoreLogs` 最多返回的行数
pub const MAX_BATCH: u32 = 1000;

#[derive(Clone, Default)]
pub struct CoreLogs(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    lines: VecDeque<LogLine>,
    next_seq: u64,
    file: Option<LogFile>,
}

struct LogFile {
    path: PathBuf,
    file: File,
    size: u64,
}

impl CoreLogs {
    /// 同时写入 `path`；打不开时只保留内存中的部分
    pub fn with_file(path: PathBuf) -> Self {
        let logs = Self::default();
        match LogFile::open(path) {
            Ok(file) => logs.0.lock().unwrap().file = Some(file),
            Err(e) => tracing::warn!("cannot open the core log: {e}"),
        }
        logs
    }

    pub fn push(&self, line: &str) {
        let mut line = line.trim_end().to_owned();
        if line.len() > MAX_LINE {
            let mut end = MAX_LINE;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
        }
        let mut inner = self.0.lock().unwrap();
        if let Some(file) = &mut inner.file
            && let Err(e) = file.append(&line)
        {
            tracing::warn!("cannot write the core log: {e}");
            inner.file = None;
        }
        let seq = inner.next_seq;
        inner.next_seq += 1;
        if inner.lines.len() == CAPACITY {
            inner.lines.pop_front();
        }
        inner.lines.push_back(LogLine { seq, line });
    }

    /// 序号不小于 `since` 的行，最多 `max` 行；返回下次读取用的序号。已经被挤出缓冲的行直接跳过
    pub fn since(&self, since: u64, max: u32) -> (Vec<LogLine>, u64) {
        let inner = self.0.lock().unwrap();
        let lines: Vec<LogLine> =
            inner.lines.iter().filter(|l| l.seq >= since).take(max.min(MAX_BATCH) as usize).cloned().collect();
        let next = lines.last().map_or(inner.next_seq, |l| l.seq + 1);
        (lines, next)
    }

    /// 最后 `n` 行
    pub fn tail(&self, n: usize) -> Vec<String> {
        let inner = self.0.lock().unwrap();
        inner.lines.iter().skip(inner.lines.len().saturating_sub(n)).map(|l| l.line.clone()).collect()
    }

    /// 换了所有者时清空，上一个用户内核的输出不给下一个用户看；序号继续递增
    pub fn clear(&self) {
        self.0.lock().unwrap().lines.clear();
    }

    pub fn next_seq(&self) -> u64 {
        self.0.lock().unwrap().next_seq
    }
}

impl LogFile {
    fn open(path: PathBuf) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self { path, file, size })
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        if self.size >= MAX_FILE {
            let old = self.path.with_extension("log.1");
            fs::rename(&self.path, old)?;
            *self = Self::open(self.path.clone())?;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.size += line.len() as u64 + 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.line.as_str()).collect()
    }

    #[test]
    fn reads_incrementally() {
        let logs = CoreLogs::default();
        assert_eq!(logs.since(0, 10), (vec![], 0));
        for i in 0..5 {
            logs.push(&format!("line {i}\r\n"));
        }
        let (lines, next) = logs.since(0, 2);
        assert_eq!((texts(&lines), next), (vec!["line 0", "line 1"], 2));
        let (lines, next) = logs.since(next, 10);
        assert_eq!((texts(&lines), next), (vec!["line 2", "line 3", "line 4"], 5));
        assert_eq!(logs.since(next, 10), (vec![], 5));
        // 客户端的序号来自上一次服务进程，比当前的大
        assert_eq!(logs.since(99, 10), (vec![], 5));
        assert_eq!(logs.tail(2), ["line 3", "line 4"]);
    }

    #[test]
    fn drops_old_lines() {
        let logs = CoreLogs::default();
        for i in 0..CAPACITY + 10 {
            logs.push(&i.to_string());
        }
        let (lines, next) = logs.since(0, 1);
        assert_eq!((lines[0].seq, next), (10, 11));
        assert_eq!(logs.next_seq(), CAPACITY as u64 + 10);
        logs.push(&"é".repeat(MAX_LINE));
        assert!(logs.tail(1)[0].len() <= MAX_LINE);
    }

    #[test]
    fn writes_and_rotates_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.log");
        let logs = CoreLogs::with_file(path.clone());
        logs.push("first");
        assert_eq!(fs::read_to_string(&path).unwrap(), "first\n");
        logs.0.lock().unwrap().file.as_mut().unwrap().size = MAX_FILE;
        logs.push("second");
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        assert_eq!(fs::read_to_string(dir.path().join("core.log.1")).unwrap(), "first\n");
    }
}
