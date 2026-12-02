//! 重试与退避策略（docs/02-core.md §4、§5、§9）。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 崩溃恢复：按 1 秒、2 秒、4 秒退避重启；60 秒内崩溃超过 3 次就放弃
#[derive(Debug, Default)]
pub struct CrashTracker {
    crashes: VecDeque<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashDecision {
    /// 等待后重启；`attempt` 从 1 开始
    Retry {
        delay: Duration,
        attempt: u32,
    },
    GiveUp,
}

impl CrashTracker {
    const WINDOW: Duration = Duration::from_secs(60);
    const MAX_CRASHES: usize = 3;

    pub fn record(&mut self, now: Instant) -> CrashDecision {
        while self.crashes.front().is_some_and(|t| now.duration_since(*t) > Self::WINDOW) {
            self.crashes.pop_front();
        }
        self.crashes.push_back(now);
        let count = self.crashes.len();
        if count > Self::MAX_CRASHES {
            return CrashDecision::GiveUp;
        }
        let attempt = count as u32;
        CrashDecision::Retry { delay: Duration::from_secs(1 << (attempt - 1)), attempt }
    }

    /// 用户手动启动或修改配置后重新计数
    pub fn reset(&mut self) {
        self.crashes.clear();
    }
}

/// 指数退避
#[derive(Clone, Debug)]
pub struct ExpBackoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl ExpBackoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        Self { initial, max, next: initial }
    }

    /// 就绪探测：50 ms → 800 ms
    pub fn readiness() -> Self {
        Self::new(Duration::from_millis(50), Duration::from_millis(800))
    }

    /// 实时流断线重连：0.5 秒 → 5 秒
    pub fn stream() -> Self {
        Self::new(Duration::from_millis(500), Duration::from_secs(5))
    }

    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }

    pub fn reset(&mut self) {
        self.next = self.initial;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_tracker() {
        let t0 = Instant::now();
        let mut tracker = CrashTracker::default();
        let s = Duration::from_secs;
        assert_eq!(tracker.record(t0), CrashDecision::Retry { delay: s(1), attempt: 1 });
        assert_eq!(tracker.record(t0 + s(5)), CrashDecision::Retry { delay: s(2), attempt: 2 });
        assert_eq!(tracker.record(t0 + s(10)), CrashDecision::Retry { delay: s(4), attempt: 3 });
        assert_eq!(tracker.record(t0 + s(20)), CrashDecision::GiveUp);

        let mut tracker = CrashTracker::default();
        tracker.record(t0);
        tracker.record(t0 + s(30));
        tracker.record(t0 + s(50));
        // 第一次崩溃已经超出 60 秒窗口
        assert_eq!(tracker.record(t0 + s(61)), CrashDecision::Retry { delay: s(4), attempt: 3 });
        tracker.reset();
        assert_eq!(tracker.record(t0 + s(62)), CrashDecision::Retry { delay: s(1), attempt: 1 });
    }

    #[test]
    fn exp_backoff() {
        let mut b = ExpBackoff::readiness();
        let delays: Vec<u128> = (0..6).map(|_| b.next_delay().as_millis()).collect();
        assert_eq!(delays, [50, 100, 200, 400, 800, 800]);
        b.reset();
        assert_eq!(b.next_delay().as_millis(), 50);
    }
}
