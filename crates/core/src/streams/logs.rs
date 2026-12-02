//! 日志：合并成批推送；接收方处理不过来时先积压，积压满了丢弃最旧的并计数。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use cg_mihomo::{LogLevel, LogMessage};
use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;

use super::{Connect, Feed, Reset, Source};

/// 每个订阅的通道能容纳的批数
pub(super) const CHANNEL_CAPACITY: usize = 16;
pub(super) const BATCH_SIZE: usize = 200;
pub(super) const BATCH_INTERVAL: Duration = Duration::from_millis(100);
/// 每个订阅最多积压的条数，与界面的环形缓冲一致
pub(super) const MAX_BACKLOG: usize = 5000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// 收到的时间
    pub time: DateTime<Utc>,
    pub level: LogLevel,
    pub payload: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogBatch {
    pub entries: Vec<LogEntry>,
    /// 上一批之后因为来不及处理而丢弃的条数
    pub dropped: usize,
}

pub(super) struct LogSink {
    pub(super) id: u64,
    pub(super) level: LogLevel,
    pub(super) tx: mpsc::Sender<LogBatch>,
}

#[derive(Default)]
struct Backlog {
    entries: VecDeque<LogEntry>,
    dropped: usize,
}

impl Backlog {
    fn push(&mut self, entry: LogEntry) {
        if self.entries.len() == MAX_BACKLOG {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(entry);
    }
}

#[derive(Default)]
pub(super) struct LogsFeed {
    batch: Vec<LogEntry>,
    flush_at: Option<Instant>,
    backlog: HashMap<u64, Backlog>,
}

impl Feed for LogsFeed {
    type Demand = Vec<LogSink>;
    type Params = LogLevel;
    type Item = LogMessage;

    fn params(sinks: &Vec<LogSink>) -> Option<LogLevel> {
        sinks.iter().map(|s| s.level).filter(|level| *level != LogLevel::Silent).min()
    }

    fn connect(source: &dyn Source, level: &LogLevel) -> Connect<LogMessage> {
        source.logs(*level)
    }

    fn item(&mut self, message: LogMessage, sinks: &Vec<LogSink>, now: Instant) {
        self.batch.push(LogEntry { time: Utc::now(), level: message.level, payload: message.payload });
        if self.batch.len() >= BATCH_SIZE {
            self.flush(sinks, now);
        } else {
            self.flush_at.get_or_insert(now + BATCH_INTERVAL);
        }
    }

    fn lost(&mut self, sinks: &Vec<LogSink>) {
        self.flush(sinks, Instant::now());
    }

    fn reset(&mut self, why: Reset, sinks: &Vec<LogSink>) {
        match why {
            // 内核退出前的最后几条日志对排查问题最有用
            Reset::CoreStopped => self.flush(sinks, Instant::now()),
            Reset::Unsubscribed => *self = Self::default(),
        }
    }

    fn flush_at(&self) -> Option<Instant> {
        self.flush_at
    }

    fn flush(&mut self, sinks: &Vec<LogSink>, now: Instant) {
        let batch = std::mem::take(&mut self.batch);
        self.flush_at = None;
        self.backlog.retain(|id, _| sinks.iter().any(|s| s.id == *id));
        for sink in sinks {
            let backlog = self.backlog.entry(sink.id).or_default();
            for entry in batch.iter().filter(|e| e.level >= sink.level) {
                backlog.push(entry.clone());
            }
            if backlog.entries.is_empty() && backlog.dropped == 0 {
                continue;
            }
            let out = LogBatch {
                entries: backlog.entries.drain(..).collect(),
                dropped: std::mem::take(&mut backlog.dropped),
            };
            // 通道关闭说明订阅正在释放，直接丢弃
            if let Err(TrySendError::Full(out)) = sink.tx.try_send(out) {
                backlog.entries = out.entries.into();
                backlog.dropped = out.dropped;
                self.flush_at = Some(now + BATCH_INTERVAL);
            }
        }
    }
}
