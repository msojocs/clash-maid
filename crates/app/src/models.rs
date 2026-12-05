//! 界面侧的状态：把 AppCore 的 watch 通道搬进 GPUI 实体，视图观察这些实体重绘（docs/06-ui.md §2）。
//!
//! 设置和 clash-base 用 [`Synced`]：修改先叠加在界面的值上立即显示，AppCore 落盘、执行完副作用后再去掉。
//! 失败时 AppCore 会发布回滚后的值，界面随之恢复。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cm_config::{AppSettings, ClashBase, DnsConfig, Profiles, Uid};
use cm_core::core::manager::RunState;
use cm_core::profiles::TaskStatus;
use cm_core::proxies::{DelayMap, ProxyView};
use cm_core::runtime::RuntimeConfig;
use cm_core::settings::Timing;
use cm_core::sysproxy::SysProxyStatus;
use cm_core::{AppCore, CoreTask};
use cm_mihomo::Traffic;
use gpui_kit::{App, AppContext as _, Context, Entity, Task};
use tokio::sync::watch;

use crate::app::connections::ConnectionsModel;
use crate::app::geo::GeoModel;
use crate::app::home::HomeModel;
use crate::app::icons::IconsModel;
use crate::app::logs::LogsModel;
use crate::app::rules::RulesModel;
use crate::app::service::ServiceManager;
use crate::app::unlock::UnlockModel;
use crate::app::update::AppUpdateModel;
use crate::app::upgrade::CoreUpgrade;
use crate::app::{self, notify};

/// 文本框停止输入这么久之后才提交
const TEXT_DEBOUNCE: Duration = Duration::from_millis(600);

/// 只读的状态，跟随 watch 通道
pub struct Live<T> {
    value: T,
}

impl<T: Clone + 'static> Live<T> {
    pub fn new(mut rx: watch::Receiver<T>, cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self { value: rx.borrow_and_update().clone() });
        let weak = entity.downgrade();
        cx.spawn(async move |cx| {
            while rx.changed().await.is_ok() {
                let value = rx.borrow_and_update().clone();
                let updated = weak.update(cx, |live, cx| {
                    live.value = value;
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        entity
    }

    pub fn get(&self) -> &T {
        &self.value
    }
}

/// 一次修改。会先后作用在界面的值和存储的值上，所以必须是幂等的：把字段设成某个值，而不是取反。
pub type Edit<T> = Arc<dyn Fn(&mut T) + Send + Sync>;

/// 修改成功之后执行（失败时已经提示过错误）
pub type Applied = Box<dyn FnOnce(&mut App)>;

pub trait Store: Clone + Send + Sync + 'static {
    fn submit(core: &AppCore, timing: Timing, edit: Edit<Self>) -> CoreTask<()>;
}

impl Store for AppSettings {
    fn submit(core: &AppCore, timing: Timing, edit: Edit<Self>) -> CoreTask<()> {
        core.update_settings(timing, move |settings| edit(settings))
    }
}

impl Store for ClashBase {
    fn submit(core: &AppCore, timing: Timing, edit: Edit<Self>) -> CoreTask<()> {
        core.update_base(timing, move |mapping| {
            let mut base = ClashBase(std::mem::take(mapping));
            edit(&mut base);
            *mapping = base.0;
        })
    }
}

/// 可修改的配置
pub struct Synced<T> {
    core: AppCore,
    /// AppCore 发布的值
    confirmed: Arc<T>,
    /// `confirmed` 叠加上未完成的修改，界面显示这个
    view: Arc<T>,
    /// 已提交、还没完成的修改
    pending: Vec<(u64, Edit<T>)>,
    /// 等待去抖的文本修改
    queued: Vec<Edit<T>>,
    flush: Option<Task<()>>,
    next_id: u64,
}

impl<T: Store> Synced<T> {
    pub fn new(core: AppCore, mut rx: watch::Receiver<Arc<T>>, cx: &mut App) -> Entity<Self> {
        let confirmed = rx.borrow_and_update().clone();
        let entity = cx.new(|_| Self {
            core,
            view: confirmed.clone(),
            confirmed,
            pending: Vec::new(),
            queued: Vec::new(),
            flush: None,
            next_id: 0,
        });
        let weak = entity.downgrade();
        cx.spawn(async move |cx| {
            while rx.changed().await.is_ok() {
                let value = rx.borrow_and_update().clone();
                let updated = weak.update(cx, |this, cx| {
                    this.confirmed = value;
                    this.recompute();
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        entity
    }

    pub fn get(&self) -> &Arc<T> {
        &self.view
    }

    fn recompute(&mut self) {
        if self.pending.is_empty() && self.queued.is_empty() {
            self.view = self.confirmed.clone();
            return;
        }
        let mut value = T::clone(&self.confirmed);
        for (_, edit) in &self.pending {
            edit(&mut value);
        }
        for edit in &self.queued {
            edit(&mut value);
        }
        self.view = Arc::new(value);
    }

    pub fn update(
        &mut self,
        timing: Timing,
        edit: impl Fn(&mut T) + Send + Sync + 'static,
        applied: Option<Applied>,
        cx: &mut Context<Self>,
    ) {
        // 保持修改的先后顺序
        self.flush(cx);
        self.submit(timing, Arc::new(edit), applied, cx);
    }

    /// 文本框的修改：停止输入一段时间后合并提交
    pub fn update_text(&mut self, edit: impl Fn(&mut T) + Send + Sync + 'static, cx: &mut Context<Self>) {
        self.queued.push(Arc::new(edit));
        self.recompute();
        cx.notify();
        self.flush = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TEXT_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.submit_queued(cx));
        }));
    }

    /// 立即提交等待去抖的修改（退出前、其他修改之前）
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        self.flush = None;
        self.submit_queued(cx);
    }

    fn submit_queued(&mut self, cx: &mut Context<Self>) {
        if self.queued.is_empty() {
            return;
        }
        let edits = std::mem::take(&mut self.queued);
        let edit: Edit<T> = Arc::new(move |value: &mut T| {
            for edit in &edits {
                edit(value);
            }
        });
        self.submit(Timing::Debounced, edit, None, cx);
    }

    fn submit(&mut self, timing: Timing, edit: Edit<T>, applied: Option<Applied>, cx: &mut Context<Self>) {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.push((id, edit.clone()));
        self.recompute();
        cx.notify();
        let task = T::submit(&self.core, timing, edit);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let ok = result.is_ok();
            let _ = this.update(cx, |this, cx| {
                this.pending.retain(|(i, _)| *i != id);
                this.recompute();
                cx.notify();
                if let Err(e) = result {
                    notify::core_error(&e, cx);
                }
            });
            // 不在模型的回调里执行，免得 applied 再读这个模型
            if ok && let Some(applied) = applied {
                cx.update(applied);
            }
        })
        .detach();
    }
}

#[derive(Clone)]
pub struct Models {
    pub settings: Entity<Synced<AppSettings>>,
    pub base: Entity<Synced<ClashBase>>,
    /// DNS 覆写的配置（dns.yaml）
    pub dns: Entity<Live<Arc<DnsConfig>>>,
    pub run: Entity<Live<Arc<RunState>>>,
    pub profiles: Entity<Live<Arc<Profiles>>>,
    pub profile_status: Entity<Live<Arc<HashMap<Uid, TaskStatus>>>>,
    /// 正在切换激活的订阅 uid；切换期间禁止重复点击切换
    pub switching_profile: Entity<Option<Uid>>,
    /// 内核正在用的配置，增强项的日志在这里
    pub runtime: Entity<Live<Option<Arc<RuntimeConfig>>>>,
    pub proxies: Entity<Live<Arc<ProxyView>>>,
    pub delays: Entity<Live<DelayMap>>,
    pub traffic: Entity<Live<Traffic>>,
    pub sysproxy: Entity<Live<SysProxyStatus>>,
    pub upgrade: Entity<CoreUpgrade>,
    pub app_update: Entity<AppUpdateModel>,
    pub geo: Entity<GeoModel>,
    pub service: Entity<ServiceManager>,
    pub logs: Entity<LogsModel>,
    pub connections: Entity<ConnectionsModel>,
    pub rules: Entity<RulesModel>,
    pub home: Entity<HomeModel>,
    pub unlock: Entity<UnlockModel>,
    pub icons: Entity<IconsModel>,
}

impl Models {
    pub fn new(core: &AppCore, cx: &mut App) -> Self {
        let run = Live::new(core.run_state(), cx);
        let traffic = Live::new(core.streams().traffic(), cx);
        Self {
            settings: Synced::new(core.clone(), core.settings(), cx),
            base: Synced::new(core.clone(), core.base(), cx),
            dns: Live::new(core.dns(), cx),
            run: run.clone(),
            profiles: Live::new(core.profiles().subscribe(), cx),
            profile_status: Live::new(core.profiles().status(), cx),
            switching_profile: cx.new(|_| None),
            runtime: Live::new(core.runtime_config(), cx),
            proxies: Live::new(core.proxies().subscribe(), cx),
            delays: Live::new(core.proxies().delays().subscribe(), cx),
            home: HomeModel::new(core, &traffic, cx),
            traffic,
            sysproxy: Live::new(core.sysproxy().status(), cx),
            upgrade: CoreUpgrade::new(core, cx),
            app_update: AppUpdateModel::new(core, cx),
            geo: GeoModel::new(core, cx),
            service: ServiceManager::new(core, cx),
            logs: LogsModel::new(core, cx),
            connections: ConnectionsModel::new(core, cx),
            rules: RulesModel::new(core, &run, cx),
            unlock: UnlockModel::new(cx),
            icons: IconsModel::new(cx),
        }
    }
}

pub fn settings(cx: &App) -> Arc<AppSettings> {
    app::models(cx).settings.read(cx).get().clone()
}

pub fn base(cx: &App) -> Arc<ClashBase> {
    app::models(cx).base.read(cx).get().clone()
}

pub fn update_settings(cx: &mut App, timing: Timing, edit: impl Fn(&mut AppSettings) + Send + Sync + 'static) {
    update_settings_then(cx, timing, edit, None);
}

pub fn update_settings_then(
    cx: &mut App,
    timing: Timing,
    edit: impl Fn(&mut AppSettings) + Send + Sync + 'static,
    applied: Option<Applied>,
) {
    let model = app::models(cx).settings.clone();
    model.update(cx, |model, cx| model.update(timing, edit, applied, cx));
}

pub fn update_settings_text(cx: &mut App, edit: impl Fn(&mut AppSettings) + Send + Sync + 'static) {
    let model = app::models(cx).settings.clone();
    model.update(cx, |model, cx| model.update_text(edit, cx));
}

pub fn update_base(cx: &mut App, timing: Timing, edit: impl Fn(&mut ClashBase) + Send + Sync + 'static) {
    update_base_then(cx, timing, edit, None);
}

pub fn update_base_then(
    cx: &mut App,
    timing: Timing,
    edit: impl Fn(&mut ClashBase) + Send + Sync + 'static,
    applied: Option<Applied>,
) {
    let model = app::models(cx).base.clone();
    model.update(cx, |model, cx| model.update(timing, edit, applied, cx));
}

/// 端口等逐字输入的字段：停止输入后再提交，免得每个中间值都重载内核
pub fn update_base_text(cx: &mut App, edit: impl Fn(&mut ClashBase) + Send + Sync + 'static) {
    let model = app::models(cx).base.clone();
    model.update(cx, |model, cx| model.update_text(edit, cx));
}
