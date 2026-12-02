//! 日志页的数据（docs/06-ui.md §5）：最近 5000 条、显示的级别、暂停状态。放在全局，切换页面后还在；
//! 只在有页面查看时订阅内核日志。
//!
//! 每条日志有一个只增不减的序号，页面据此增量更新列表：缓冲满了从前面挤掉，新的接在后面。

use std::collections::VecDeque;

use cg_core::AppCore;
use cg_core::streams::{LogBatch, LogEntry};
use cg_mihomo::LogLevel;
use gpui_kit::{App, AppContext as _, Context, Entity, Task};

pub const CAPACITY: usize = 5000;

pub struct LogsModel {
    core: AppCore,
    level: LogLevel,
    entries: VecDeque<LogEntry>,
    /// `entries[0]` 的序号
    first: u64,
    paused: bool,
    /// 暂停期间收到的日志，继续时补上
    held: VecDeque<LogEntry>,
    /// 来不及处理而丢弃的条数，包括暂停期间超出上限的
    dropped: usize,
    viewers: usize,
    /// 持有日志订阅，drop 时释放
    pump: Option<Task<()>>,
}

impl LogsModel {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self {
            core: core.clone(),
            level: LogLevel::Info,
            entries: VecDeque::new(),
            first: 0,
            paused: false,
            held: VecDeque::new(),
            dropped: 0,
            viewers: 0,
            pump: None,
        })
    }

    pub fn level(&self) -> LogLevel {
        self.level
    }

    pub fn first(&self) -> u64 {
        self.first
    }

    /// 下一条日志的序号
    pub fn end(&self) -> u64 {
        self.first + self.entries.len() as u64
    }

    pub fn get(&self, seq: u64) -> Option<&LogEntry> {
        self.entries.get(usize::try_from(seq.checked_sub(self.first)?).ok()?)
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn held(&self) -> usize {
        self.held.len()
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// 缓冲里已有的更详细的日志在页面上过滤掉
    pub fn set_level(&mut self, level: LogLevel, cx: &mut Context<Self>) {
        if level == self.level {
            return;
        }
        self.level = level;
        if self.pump.is_some() {
            self.subscribe(cx);
        }
        cx.notify();
    }

    pub fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.paused = paused;
        if !paused {
            let held = std::mem::take(&mut self.held);
            self.append(held);
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.first = self.end();
        self.entries.clear();
        self.held.clear();
        self.dropped = 0;
        cx.notify();
    }

    /// 页面打开时调用，与 [`Self::release`] 成对
    pub fn acquire(&mut self, cx: &mut Context<Self>) {
        self.viewers += 1;
        if self.viewers == 1 {
            self.subscribe(cx);
        }
    }

    pub fn release(&mut self) {
        self.viewers = self.viewers.saturating_sub(1);
        if self.viewers == 0 {
            self.pump = None;
        }
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        // 先释放旧的订阅，免得两个级别同时连接
        self.pump = None;
        let mut logs = self.core.streams().logs(self.level);
        self.pump = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = logs.recv().await {
                if this.update(cx, |this, cx| this.receive(batch, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn receive(&mut self, batch: LogBatch, cx: &mut Context<Self>) {
        self.dropped += batch.dropped;
        if self.paused {
            for entry in batch.entries {
                if self.held.len() == CAPACITY {
                    self.held.pop_front();
                    self.dropped += 1;
                }
                self.held.push_back(entry);
            }
        } else {
            self.append(batch.entries);
        }
        cx.notify();
    }

    fn append(&mut self, entries: impl IntoIterator<Item = LogEntry>) {
        for entry in entries {
            if self.entries.len() == CAPACITY {
                self.entries.pop_front();
                self.first += 1;
            }
            self.entries.push_back(entry);
        }
    }
}
