//! 内核输出：写入滚动的 core.log，并在内存中保留最近 200 行（docs/01-overview.md §8）。

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::logging::{FileSink, Limits};

pub const TAIL_LINES: usize = 200;

pub struct CoreOutput {
    tail: Mutex<VecDeque<String>>,
    file: Option<FileSink>,
}

impl CoreOutput {
    /// `file` 为 None 时只保留内存中的尾部
    pub fn new(file: Option<FileSink>) -> Arc<Self> {
        Arc::new(Self { tail: Mutex::new(VecDeque::with_capacity(TAIL_LINES)), file })
    }

    pub fn push(&self, line: String) {
        if let Some(file) = &self.file {
            let mut record = Vec::with_capacity(line.len() + 1);
            record.extend_from_slice(line.as_bytes());
            record.push(b'\n');
            file.write(record);
        }
        let mut tail = self.tail.lock();
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }

    /// 新一次启动前清空内存中的尾部，让错误详情只包含本次的输出
    pub fn begin(&self, banner: String) {
        self.tail.lock().clear();
        self.push(banner);
    }

    pub fn tail(&self) -> Vec<String> {
        self.tail.lock().iter().cloned().collect()
    }

    pub fn set_limits(&self, limits: Limits) {
        if let Some(file) = &self.file {
            file.set_limits(limits);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_is_bounded() {
        let out = CoreOutput::new(None);
        for i in 0..250 {
            out.push(i.to_string());
        }
        let tail = out.tail();
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail[0], "50");
        out.begin("start".into());
        assert_eq!(out.tail(), ["start"]);
    }
}
