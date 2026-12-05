//! tokio 与 GPUI 的桥接（docs/01-overview.md §7.2、§7.5）。
//!
//! `cm-core` 的公开异步操作都在 tokio 上执行，返回与执行器无关的 [`CoreTask`]，
//! UI 可以在 GPUI 的执行器里直接 `await`。

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::error::{CoreError, Result};

/// `JoinHandle` 的薄包装：把 `JoinError` 展平进 [`CoreError`]。
///
/// 默认情况下 drop 不会取消任务（与 `JoinHandle` 相同）；用 [`CoreTask::spawn_cancellable`]
/// 创建的任务在 drop 时触发取消令牌，适用于订阅下载、批量测速这类长任务。
#[must_use = "drop a CoreTask only if the result is not needed"]
pub struct CoreTask<T> {
    handle: JoinHandle<Result<T>>,
    _cancel: Option<DropGuard>,
}

impl<T: Send + 'static> CoreTask<T> {
    pub fn spawn(rt: &Handle, fut: impl Future<Output = Result<T>> + Send + 'static) -> Self {
        Self { handle: rt.spawn(fut), _cancel: None }
    }

    /// 任务拿到一个取消令牌；`CoreTask` 被 drop 时令牌被取消
    pub fn spawn_cancellable<F, Fut>(rt: &Handle, f: F) -> Self
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let token = CancellationToken::new();
        let handle = rt.spawn(f(token.clone()));
        Self { handle, _cancel: Some(token.drop_guard()) }
    }

    /// 已经有结果时直接返回，不经过 tokio
    pub fn ready(rt: &Handle, result: Result<T>) -> Self {
        Self::spawn(rt, async move { result })
    }

    /// 不关心结果，任务继续执行到结束（可取消的任务也不再被取消）
    pub fn detach(self) {
        if let Some(guard) = self._cancel {
            guard.disarm();
        }
    }
}

impl<T> Future for CoreTask<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.handle).poll(cx).map(|r| r.unwrap_or_else(|e| Err(CoreError::from(e))))
    }
}

/// 在取消令牌触发时提前返回 `Cancelled`
pub async fn cancellable<T>(token: &CancellationToken, fut: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::select! {
        biased;
        () = token.cancelled() => Err(CoreError::cancelled()),
        r = fut => r,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn drop_cancels() {
        let rt = Handle::current();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let task = CoreTask::<()>::spawn_cancellable(&rt, |token| async move {
            token.cancelled().await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        drop(task);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let task = CoreTask::spawn_cancellable(&rt, |token| async move { cancellable(&token, async { Ok(42) }).await });
        assert_eq!(task.await.unwrap(), 42);
    }

    #[test]
    fn awaitable_outside_tokio() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let task = CoreTask::spawn(rt.handle(), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(7)
        });
        // 用与 tokio 无关的执行器等待
        assert_eq!(futures::executor::block_on(task).unwrap(), 7);
    }
}
