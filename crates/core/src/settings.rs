//! SettingsService：设置的修改入口与副作用调度（docs/04-config.md §3.3、§5）。
//!
//! 修改立即落盘并发布，副作用按批执行：含 `RUNTIME_CONFIG` 的修改等待 300 ms，期间的修改合并成一批；
//! 其他修改立即执行。批次执行期间新的修改排队等待，所以一批的回滚不会覆盖之后的修改。

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;

use cg_config::store::Persist;
use cg_config::{AppSettings, Change, ClashBase, ConfigStore, DnsConfig, Effects};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_yaml_ng::Mapping;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::error::{CoreError, Result};
use crate::events::{CoreEvent, Notice, NoticeLevel};

const DEBOUNCE: Duration = Duration::from_millis(300);

/// 执行顺序：先让内核用上新配置，再启动 PAC 服务、指向它的系统代理，最后是不影响连通性的部分
const ORDER: &[Effects] = &[
    Effects::RESTART_CORE,
    Effects::RUNTIME_CONFIG,
    Effects::PAC_SERVER,
    Effects::SYSPROXY,
    Effects::SYSPROXY_GUARD,
    Effects::AUTOSTART,
    Effects::HOTKEYS,
    Effects::LOGGING,
    Effects::SCHEDULER,
    Effects::LANGUAGE,
    Effects::THEME,
    Effects::TRAY,
];

/// 副作用的执行者。一次只会收到一个标志。
///
/// 处理函数里不能再调用 [`SettingsService`] 的修改方法：批次执行期间修改会排队，导致死锁。
pub trait EffectHandler: Send + Sync {
    fn run(&self, effect: Effects) -> BoxFuture<'_, Result<()>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Timing {
    /// 拖动滑块、连续输入等：重新生成配置前等待 300 ms，合并期间的修改
    #[default]
    Debounced,
    /// 开关、托盘菜单等：立即执行
    Immediate,
}

pub struct SettingsDeps {
    pub settings: Arc<ConfigStore<AppSettings>>,
    pub base: Arc<ConfigStore<ClashBase>>,
    pub dns: Arc<ConfigStore<DnsConfig>>,
    pub events: broadcast::Sender<CoreEvent>,
}

#[derive(Clone)]
pub struct SettingsService {
    inner: Arc<Inner>,
}

struct Inner {
    deps: SettingsDeps,
    handlers: Mutex<HashMap<Effects, Arc<dyn EffectHandler>>>,
    /// 待执行的批次；执行期间一直持有，新的修改在锁上排队
    batch: tokio::sync::Mutex<Batch>,
    wake: mpsc::UnboundedSender<()>,
}

#[derive(Default)]
struct Batch {
    /// 每个 store 的合并修改：第一次修改前的值 → 最新值
    settings: Option<Change<AppSettings>>,
    base: Option<Change<ClashBase>>,
    dns: Option<Change<DnsConfig>>,
    immediate: bool,
    deadline: Option<Instant>,
    waiters: Vec<oneshot::Sender<Result<()>>>,
}

impl Batch {
    fn due(&self) -> Option<Instant> {
        let deadline = self.deadline?;
        Some(if self.immediate { Instant::now() } else { deadline })
    }

    /// 按合并后的修改重新计算：改了又改回来的字段没有副作用
    fn effects(&self) -> Effects {
        let mut effects = Effects::empty();
        if let Some(c) = &self.settings {
            effects |= AppSettings::effects(&c.old, &c.new);
        }
        if let Some(c) = &self.base {
            effects |= ClashBase::effects(&c.old, &c.new);
        }
        if let Some(c) = &self.dns
            && c.old != c.new
        {
            effects |= Effects::RUNTIME_CONFIG;
        }
        // 重启时会重新生成配置
        if effects.contains(Effects::RESTART_CORE) {
            effects.remove(Effects::RUNTIME_CONFIG);
        }
        effects
    }
}

fn merge<T>(slot: &mut Option<Change<T>>, change: Change<T>) {
    *slot = Some(match slot.take() {
        Some(first) => Change { old: first.old, new: change.new },
        None => change,
    });
}

impl SettingsService {
    pub fn spawn(rt: &Handle, deps: SettingsDeps) -> Self {
        let (wake, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            deps,
            handlers: Mutex::new(HashMap::new()),
            batch: tokio::sync::Mutex::new(Batch::default()),
            wake,
        });
        rt.spawn(run_batches(Arc::downgrade(&inner), rx));
        Self { inner }
    }

    /// 为 `effects` 中的每个标志注册处理者，后注册的覆盖先注册的
    pub fn register(&self, effects: Effects, handler: Arc<dyn EffectHandler>) {
        let mut handlers = self.inner.handlers.lock();
        for flag in effects.iter() {
            handlers.insert(flag, handler.clone());
        }
    }

    /// 修改 settings.yaml。等副作用执行完才返回；事务性副作用失败时修改被撤销，返回该错误。
    pub async fn update_settings(&self, timing: Timing, f: impl FnOnce(&mut AppSettings)) -> Result<()> {
        let store = &self.inner.deps.settings;
        self.inner.submit(timing, |b| &mut b.settings, AppSettings::effects, store.update(f)).await
    }

    /// 修改 clash-base.yaml
    pub async fn update_base(&self, timing: Timing, f: impl FnOnce(&mut Mapping)) -> Result<()> {
        let store = &self.inner.deps.base;
        self.inner.submit(timing, |b| &mut b.base, ClashBase::effects, store.update(|b| f(&mut b.0))).await
    }

    /// 修改 dns.yaml
    pub async fn update_dns(&self, timing: Timing, f: impl FnOnce(&mut DnsConfig)) -> Result<()> {
        let store = &self.inner.deps.dns;
        self.inner.submit(timing, |b| &mut b.dns, |_, _| Effects::RUNTIME_CONFIG, store.update(f)).await
    }

    /// 用户手工编辑文件之后重新读取三个文件。任何一个解析失败时，已经读取的照常生效，返回第一个错误。
    pub async fn reload(&self) -> Result<()> {
        let deps = &self.inner.deps;
        let results = [
            self.inner
                .submit(Timing::Immediate, |b| &mut b.settings, AppSettings::effects, deps.settings.reload())
                .await,
            self.inner.submit(Timing::Immediate, |b| &mut b.base, ClashBase::effects, deps.base.reload()).await,
            self.inner
                .submit(Timing::Immediate, |b| &mut b.dns, |_, _| Effects::RUNTIME_CONFIG, deps.dns.reload())
                .await,
        ];
        results.into_iter().collect()
    }
}

impl Inner {
    /// 在批次锁内执行 `op`（修改 store），把结果并入批次，然后等待批次执行完毕
    async fn submit<T: Persist>(
        &self,
        timing: Timing,
        slot: fn(&mut Batch) -> &mut Option<Change<T>>,
        effects: fn(&T, &T) -> Effects,
        op: impl Future<Output = cg_config::Result<Change<T>>>,
    ) -> Result<()> {
        let done = {
            let mut batch = self.batch.lock().await;
            let change = op.await?;
            if change.is_noop() {
                return Ok(());
            }
            let effects = effects(&change.old, &change.new);
            merge(slot(&mut batch), change);
            if timing == Timing::Immediate || !effects.contains(Effects::RUNTIME_CONFIG) {
                batch.immediate = true;
            }
            batch.deadline = Some(Instant::now() + DEBOUNCE);
            let (tx, rx) = oneshot::channel();
            batch.waiters.push(tx);
            let _ = self.wake.send(());
            rx
        };
        done.await.unwrap_or_else(|_| Err(CoreError::cancelled()))
    }

    /// 批次到期时执行并返回 None，否则返回到期时间
    async fn flush_if_due(&self) -> Option<Instant> {
        let mut batch = self.batch.lock().await;
        let due = batch.due()?;
        if due > Instant::now() {
            return Some(due);
        }
        let taken = std::mem::take(&mut *batch);
        let result = self.execute(&taken).await;
        drop(batch);
        for waiter in taken.waiters {
            let _ = waiter.send(result.clone());
        }
        None
    }

    async fn execute(&self, batch: &Batch) -> Result<()> {
        let effects = batch.effects();
        let mut done = Vec::new();
        for &effect in ORDER.iter().filter(|e| effects.contains(**e)) {
            match self.run_effect(effect).await {
                Ok(()) => done.push(effect),
                Err(e) if Effects::TRANSACTIONAL.contains(effect) => {
                    tracing::warn!(?effect, "effect failed, reverting the change: {e}");
                    self.revert(batch).await;
                    // 已经生效的副作用按原来的值再执行一次
                    for effect in done {
                        if let Err(e) = self.run_effect(effect).await {
                            tracing::warn!(?effect, "cannot restore after a failed change: {e}");
                        }
                    }
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!(?effect, "effect failed: {e}");
                    let notice = Notice::new(NoticeLevel::Warning, "notice.effect_failed", e.detail);
                    let _ = self.deps.events.send(CoreEvent::Notice(notice));
                }
            }
        }
        Ok(())
    }

    async fn run_effect(&self, effect: Effects) -> Result<()> {
        let handler = self.handlers.lock().get(&effect).cloned();
        match handler {
            Some(handler) => handler.run(effect).await,
            None => {
                tracing::debug!(?effect, "no handler registered");
                Ok(())
            }
        }
    }

    /// 持有批次锁时调用，store 的当前值一定是批次的最新值
    async fn revert(&self, batch: &Batch) {
        let results = [
            match &batch.settings {
                Some(c) => self.deps.settings.revert(c).await,
                None => Ok(true),
            },
            match &batch.base {
                Some(c) => self.deps.base.revert(c).await,
                None => Ok(true),
            },
            match &batch.dns {
                Some(c) => self.deps.dns.revert(c).await,
                None => Ok(true),
            },
        ];
        for result in results {
            if let Err(e) = result {
                tracing::error!("cannot revert the settings: {e}");
            }
        }
    }
}

async fn run_batches(inner: Weak<Inner>, mut wake: mpsc::UnboundedReceiver<()>) {
    let mut due = None;
    loop {
        tokio::select! {
            message = wake.recv() => {
                if message.is_none() {
                    return;
                }
            }
            () = sleep_until(due) => {}
        }
        let Some(inner) = inner.upgrade() else { return };
        due = inner.flush_if_due().await;
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use cg_config::settings::{CoreChannel, Theme};

    use super::*;
    use crate::error::ErrorKind;

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<Effects>>,
        fail: Mutex<Effects>,
    }

    impl EffectHandler for Recorder {
        fn run(&self, effect: Effects) -> BoxFuture<'_, Result<()>> {
            self.calls.lock().push(effect);
            let failed = self.fail.lock().contains(effect);
            Box::pin(async move {
                if failed { Err(CoreError::new(ErrorKind::Internal, format!("{effect:?} failed"))) } else { Ok(()) }
            })
        }
    }

    fn setup() -> (tempfile::TempDir, SettingsService, Arc<Recorder>, broadcast::Receiver<CoreEvent>) {
        let tmp = tempfile::tempdir().unwrap();
        let (events, rx) = broadcast::channel(8);
        let deps = SettingsDeps {
            settings: Arc::new(ConfigStore::load(tmp.path().join("settings.yaml")).0),
            base: Arc::new(ConfigStore::load(tmp.path().join("base.yaml")).0),
            dns: Arc::new(ConfigStore::load(tmp.path().join("dns.yaml")).0),
            events,
        };
        let service = SettingsService::spawn(&Handle::current(), deps);
        let recorder = Arc::new(Recorder::default());
        service.register(Effects::all(), recorder.clone());
        (tmp, service, recorder, rx)
    }

    fn take(recorder: &Recorder) -> Vec<Effects> {
        std::mem::take(&mut *recorder.calls.lock())
    }

    #[tokio::test(start_paused = true)]
    async fn debounced_changes_share_one_batch() {
        let (_tmp, service, recorder, _) = setup();
        let started = Instant::now();
        let (a, b) = tokio::join!(
            service.update_settings(Timing::Debounced, |s| s.tun.enable = true),
            service.update_base(Timing::Debounced, |b| {
                b.insert("mode".into(), "global".into());
            }),
        );
        a.unwrap();
        b.unwrap();
        assert!(started.elapsed() >= DEBOUNCE);
        assert_eq!(take(&recorder), [Effects::RUNTIME_CONFIG, Effects::TRAY]);

        // 改了又改回来，没有副作用
        let s = service.clone();
        let first = tokio::spawn(async move {
            s.update_base(Timing::Debounced, |b| {
                b.insert("ipv6".into(), false.into());
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        service
            .update_base(Timing::Debounced, |b| {
                b.insert("ipv6".into(), true.into());
            })
            .await
            .unwrap();
        first.await.unwrap().unwrap();
        assert_eq!(take(&recorder), []);

        // 重启内核时不再单独重新生成配置
        service
            .update_settings(Timing::Debounced, |s| {
                s.core.channel = CoreChannel::Alpha;
                s.tun.enable = false;
                s.general.theme = Theme::Dark;
            })
            .await
            .unwrap();
        assert_eq!(take(&recorder), [Effects::RESTART_CORE, Effects::THEME, Effects::TRAY]);

        // 不涉及运行时配置的修改立即执行
        let started = Instant::now();
        service.update_settings(Timing::Debounced, |s| s.general.theme = Theme::Light).await.unwrap();
        assert!(started.elapsed() < DEBOUNCE);
        assert_eq!(take(&recorder), [Effects::THEME]);
    }

    #[tokio::test]
    async fn transactional_failure_reverts() {
        let (_tmp, service, recorder, mut events) = setup();
        *recorder.fail.lock() = Effects::SYSPROXY;
        let e = service
            .update_base(Timing::Immediate, |b| {
                b.insert("mixed-port".into(), 1234.into());
            })
            .await
            .unwrap_err();
        assert_eq!(e.detail, "Effects(SYSPROXY) failed");
        assert_eq!(service.inner.deps.base.get().port("mixed-port"), Some(7897));
        // 运行时配置按原来的端口再生成一次；托盘没有执行
        assert_eq!(take(&recorder), [Effects::RUNTIME_CONFIG, Effects::SYSPROXY, Effects::RUNTIME_CONFIG]);

        // 非事务性的失败只提示
        *recorder.fail.lock() = Effects::THEME;
        service.update_settings(Timing::Immediate, |s| s.general.theme = Theme::Dark).await.unwrap();
        assert_eq!(service.inner.deps.settings.get().general.theme, Theme::Dark);
        let CoreEvent::Notice(notice) = events.recv().await.unwrap() else { panic!("expected a notice") };
        assert_eq!((notice.level, notice.key), (NoticeLevel::Warning, "notice.effect_failed"));

        // 校验失败的修改不进入批次
        let e = service.update_settings(Timing::Immediate, |s| s.latency.timeout_ms = 0).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Settings);
        assert_eq!(take(&recorder), [Effects::THEME]);
    }
}
