//! AppCore：组装所有服务，是 UI 使用 cm-core 的入口（docs/01-overview.md §5、§7）。
//!
//! 启动分两步：[`AppCore::start`] 读取配置、创建服务，之后就可以显示窗口；
//! [`AppCore::boot`] 生成运行时配置，并按上次退出时的状态启动内核。

mod diagnostics;
mod import;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use cm_config::enhance::{ScriptLimits, check_pac};
use cm_config::fs::write_atomic;
use cm_config::store::Persist;
use cm_config::{
    AppPaths, AppSettings, AppState, ClashBase, ConfigStore, DnsConfig, Effects, LoadReport, LoadSource, Profiles,
};
use cm_mihomo::{MihomoClient, TunnelMode};
use futures::future::BoxFuture;
use serde_yaml_ng::Mapping;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};

pub use self::import::HotkeyNormalizer;
use crate::controller::Controller;
use crate::core::locator::CoreLocator;
use crate::core::manager::{ApplyReport, CoreManager, CoreManagerDeps, CoreState, RunState, ServiceHealth};
use crate::core::output::CoreOutput;
use crate::core::service::ServiceClient;
use crate::core::service_admin::{ROOT_ENV, Ran, ServiceAction, ServiceAdmin, ServiceFiles};
use crate::core::upgrade::{CoreUpdate, CoreUpgrader, UpgradeProgress, Upgraded, UpgraderDeps};
use crate::core::validator::Validator;
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::{CoreEvent, Notice, NoticeLevel};
use crate::geo::{GeoData, GeoFileStatus, GeoProgress, Scope};
use crate::icons::{IconCache, IconDeps};
use crate::ipinfo::IpInfo;
use crate::logging::{self, CORE_LOG, FileSink, Limits};
use crate::profiles::scheduler::{SchedulerDeps, UpdateScheduler};
use crate::profiles::{ProfileDeps, ProfileService};
use crate::proxies::{AutoLatencyTest, DelayState, ProxyDeps, ProxyService};
use crate::runtime::service::{Candidate, RuntimeDeps, RuntimeService};
use crate::runtime::{Generator, RuntimeConfig};
use crate::settings::{EffectHandler, SettingsDeps, SettingsService, Timing};
use crate::sites::{SiteDeps, SiteTester};
use crate::streams::StreamHub;
use crate::sysproxy::{SysProxyDeps, SysProxyService};
use crate::task::CoreTask;
use crate::unlock::{UnlockDeps, UnlockResult, UnlockService, UnlockTester};
use crate::updater::{AppUpdate, AppUpdateProgress, AppUpdater, DownloadedUpdate, UpdateCheckJob, UpdaterDeps};

/// 退出时写入选择、停止内核最多等待的时间
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// 安装、修复服务之后等服务可用的时间
const SERVICE_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// 手动命令给出后，服务停止造成的租约断开在这段时间里不算崩溃
const MANUAL_MAINTENANCE: Duration = Duration::from_secs(600);
const EVENT_CAPACITY: usize = 64;
/// 定时测速在 UpdateScheduler 中的名字
pub const AUTO_LATENCY_JOB: &str = "auto-latency-test";
pub const APP_UPDATE_JOB: &str = "app-update-check";

/// 随应用安装的文件
#[derive(Clone, Debug, Default)]
pub struct Bundled {
    /// 安装方式（用于应用更新匹配对应的安装包）
    pub install_kind: cm_platform::install::InstallKind,
    /// 内置内核所在的目录
    pub core_dirs: Vec<PathBuf>,
    /// 服务程序，用于在应用里安装服务
    pub service: Option<PathBuf>,
    /// 安装服务前先把文件复制出来（AppImage：root 读不到当前用户的 FUSE 挂载目录）
    pub stage_service: bool,
    /// 是否连接系统级特权服务（正式应用开启，隔离测试关闭以免影响宿主机运行中的服务）
    pub use_system_service: bool,
}

impl Bundled {
    /// 标准安装布局：`<install>/cores/` 和同目录的服务程序（docs/07-platform.md §10.3）。geo 数据不随程序安装
    pub fn in_install_dir(install: &Path) -> Self {
        Self {
            install_kind: cm_platform::install::InstallKind::Unknown,
            core_dirs: vec![install.join("cores")],
            service: Some(install.join(cm_service_ipc::PROGRAM)),
            stage_service: false,
            use_system_service: true,
        }
    }
}

/// 应用内管理服务的结果
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceOutcome {
    /// 服务程序运行完了，附上之后的服务状态
    Done(ServiceHealth),
    /// 没有认证代理：用户在终端里运行这条命令，之后调用 [`AppCore::check_service`]
    Manual { command: String },
}

/// 启动时读取配置的情况，供 UI 提示
#[derive(Clone, Debug, Default)]
pub struct StartupReport {
    /// 数据目录里还没有设置和订阅列表：显示首次使用的引导
    pub first_run: bool,
    /// 需要提示的文件：用了备份、文件损坏、升级了版本、由更新的版本写入（只读）
    pub loads: Vec<(PathBuf, LoadReport)>,
}

/// 所有服务的句柄，可以随意克隆
#[derive(Clone)]
pub struct AppCore {
    inner: Arc<Inner>,
}

struct Inner {
    rt: Handle,
    paths: AppPaths,
    locator: Arc<CoreLocator>,
    /// 这个构建没有服务程序时为 None
    service_admin: Option<ServiceAdmin>,
    events: broadcast::Sender<CoreEvent>,
    stores: Stores,
    output: Arc<CoreOutput>,
    core: CoreManager,
    runtime: RuntimeService,
    settings: SettingsService,
    profiles: ProfileService,
    scheduler: UpdateScheduler,
    streams: StreamHub,
    proxies: ProxyService,
    sysproxy: SysProxyService,
    upgrader: Arc<CoreUpgrader>,
    updater: Arc<AppUpdater>,
    geo: Arc<GeoData>,
    sites: SiteTester,
    unlock: UnlockTester,
    icons: IconCache,
    booted: AtomicBool,
}

struct Stores {
    settings: Arc<ConfigStore<AppSettings>>,
    base: Arc<ConfigStore<ClashBase>>,
    dns: Arc<ConfigStore<DnsConfig>>,
    profiles: Arc<ConfigStore<Profiles>>,
    state: Arc<ConfigStore<AppState>>,
}

impl AppCore {
    /// 创建数据目录、读取配置、创建所有服务。不启动内核，也不生成运行时配置。
    pub fn start(paths: AppPaths, bundled: Bundled, rt: &Handle) -> CoreTask<(Self, StartupReport)> {
        let handle = rt.clone();
        CoreTask::spawn(rt, async move {
            let (stores, report) = {
                let paths = paths.clone();
                tokio::task::spawn_blocking(move || load_stores(&paths)).await??
            };
            // 补上全局增强项，修正手工编辑留下的问题；失败时照常启动
            let prepared = stores.profiles.update(|p| {
                p.normalize();
                p.ensure_globals();
            });
            if let Err(e) = prepared.await {
                tracing::warn!("cannot prepare the profile list: {e}");
            }
            let core = Self::assemble(handle, paths, bundled, stores)?;
            Ok((core, report))
        })
    }

    fn assemble(rt: Handle, paths: AppPaths, bundled: Bundled, stores: Stores) -> Result<Self> {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let controller = Controller::for_paths(&paths)?;
        let locator = Arc::new(CoreLocator::new(paths.cores_dir(), bundled.core_dirs));
        let validator = Arc::new(Validator::new(paths.mihomo_home(), paths.check_config_file()));
        let log_settings = stores.settings.get().logging.clone();
        logging::apply(&log_settings);
        let core_log = paths.logs_dir().join(CORE_LOG);
        let output = CoreOutput::new(match FileSink::open(core_log, Limits::from_settings(&log_settings)) {
            Ok(sink) => Some(sink),
            Err(e) => {
                tracing::warn!("cannot open the core log: {e}");
                None
            }
        });
        let (logs, keep_days) = (paths.logs_dir(), log_settings.keep_days);
        rt.spawn_blocking(move || match logging::prune(&logs, keep_days, SystemTime::now()) {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "old log files removed"),
            Err(e) => tracing::warn!("cannot remove old log files: {e}"),
        });

        let system_service = bundled.use_system_service.then(ServiceClient::system);
        let core = CoreManager::spawn(
            &rt,
            CoreManagerDeps {
                paths: paths.clone(),
                settings: stores.settings.clone(),
                profiles: stores.profiles.clone(),
                locator: locator.clone(),
                validator: validator.clone(),
                controller: controller.clone(),
                output: output.clone(),
                events: events.clone(),
                is_elevated: cm_platform::elevation::is_elevated(),
                service: system_service.clone(),
            },
        )?;
        let runtime = RuntimeService::spawn(
            &rt,
            RuntimeDeps {
                generator: Generator::new(paths.clone()),
                settings: stores.settings.clone(),
                base: stores.base.clone(),
                dns: stores.dns.clone(),
                profiles: stores.profiles.clone(),
                controller: controller.local().clone(),
                core: core.clone(),
                locator: locator.clone(),
                validator,
                events: events.clone(),
            },
        );
        let service_admin = bundled.service.map(|program| ServiceAdmin {
            program,
            staging: bundled.stage_service.then(|| paths.runtime_dir().join("service-install")),
            root: std::env::var_os(ROOT_ENV).map(PathBuf::from),
        });
        let upgrader = Arc::new(CoreUpgrader::new(UpgraderDeps {
            cores_dir: paths.cores_dir(),
            locator: locator.clone(),
            settings: stores.settings.clone(),
            core: core.clone(),
            config: runtime.subscribe(),
            service: system_service,
            service_admin: service_admin.clone(),
        }));
        let settings = SettingsService::spawn(
            &rt,
            SettingsDeps {
                settings: stores.settings.clone(),
                base: stores.base.clone(),
                dns: stores.dns.clone(),
                events: events.clone(),
            },
        );
        settings.register(Effects::RUNTIME_CONFIG | Effects::RESTART_CORE, Arc::new(runtime.clone()));

        let profiles = ProfileService::new(
            &rt,
            ProfileDeps {
                paths: paths.clone(),
                profiles: stores.profiles.clone(),
                runtime: runtime.clone(),
                core: core.clone(),
                events: events.clone(),
            },
        );
        let scheduler = UpdateScheduler::spawn(
            &rt,
            SchedulerDeps { profiles: profiles.clone(), settings: stores.settings.clone(), core: core.subscribe() },
        );
        settings.register(Effects::SCHEDULER, Arc::new(scheduler.clone()));
        settings.register(
            Effects::LOGGING,
            Arc::new(LoggingEffect { settings: stores.settings.clone(), output: output.clone() }),
        );

        let streams = StreamHub::new(&rt, Arc::new(core.client().clone()), core.subscribe());
        let recorder = profiles.clone();
        let proxies = ProxyService::spawn(
            &rt,
            ProxyDeps {
                api: Arc::new(core.client().clone()),
                core: core.subscribe(),
                config: runtime.subscribe(),
                settings: stores.settings.clone(),
                record_selection: Box::new(move |group, name| recorder.record_selection(group, name)),
            },
        );
        scheduler.add_job(AUTO_LATENCY_JOB, Arc::new(AutoLatencyTest(proxies.clone())));

        let sysproxy = SysProxyService::spawn(
            &rt,
            SysProxyDeps {
                detect: Box::new(cm_platform::sysproxy::detect),
                settings: stores.settings.clone(),
                state: stores.state.clone(),
                core: core.subscribe(),
                config: runtime.subscribe(),
                events: events.clone(),
            },
        );
        settings
            .register(Effects::SYSPROXY | Effects::SYSPROXY_GUARD | Effects::PAC_SERVER, Arc::new(sysproxy.clone()));
        core.set_stop_hook(Arc::new(sysproxy.clone()));
        let sites = SiteTester::new(SiteDeps {
            core: core.subscribe(),
            config: runtime.subscribe(),
            settings: stores.settings.clone(),
        });
        let unlock = UnlockTester::new(UnlockDeps {
            core: core.subscribe(),
            config: runtime.subscribe(),
            settings: stores.settings.clone(),
        });
        let icons =
            IconCache::new(IconDeps { dir: paths.icons_dir(), core: core.subscribe(), config: runtime.subscribe() });
        let geo = Arc::new(GeoData::new(paths.mihomo_home()));
        let updater = Arc::new(AppUpdater::new(UpdaterDeps {
            updates_dir: paths.updates_dir(),
            install_kind: bundled.install_kind,
            is_portable: paths.is_portable(),
            settings: stores.settings.clone(),
            state: stores.state.clone(),
            events: events.clone(),
            core: core.subscribe(),
            config: runtime.subscribe(),
        }));
        scheduler.add_job(APP_UPDATE_JOB, Arc::new(UpdateCheckJob(updater.clone())));

        Ok(Self {
            inner: Arc::new(Inner {
                rt,
                paths,
                locator,
                service_admin,
                events,
                stores,
                output,
                core,
                runtime,
                settings,
                profiles,
                scheduler,
                streams,
                proxies,
                sysproxy,
                upgrader,
                updater,
                geo,
                sites,
                unlock,
                icons,
                booted: AtomicBool::new(false),
            }),
        })
    }

    /// 生成运行时配置；上次退出时内核在运行（或者第一次启动）就下载缺少的 geo 数据、启动内核。
    /// 只执行一次，之后的调用直接返回。
    ///
    /// 当前订阅无法读取、解析或者被内核拒绝时，本次改用不含订阅的配置并发出提示，订阅列表不变。
    pub fn boot(&self) -> CoreTask<()> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let result = this.run_boot().await;
            // 内核没有启动时，上次异常退出留下的系统代理在这里恢复（docs/07-platform.md §2.6）
            if let Err(e) = this.inner.sysproxy.sync().await {
                tracing::warn!("cannot update the system proxy: {e}");
            }
            result
        })
    }

    async fn run_boot(&self) -> Result<()> {
        let inner = &self.inner;
        if inner.booted.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let mut fell_back = false;
        if let Err(e) = inner.runtime.refresh().await {
            if e.kind != ErrorKind::ProfileInvalid {
                return Err(e);
            }
            self.fall_back(e).await?;
            fell_back = true;
        }
        if !inner.stores.state.get().running {
            return Ok(());
        }
        self.ensure_geo().await;
        match inner.core.start().await {
            Err(e) if e.kind == ErrorKind::ConfigInvalid && !fell_back && self.uses_profile() => {
                // Failed 状态下下发新配置会重新启动
                self.fall_back(e).await?;
                match &inner.core.state().core {
                    CoreState::Failed { error, .. } => Err(error.clone()),
                    _ => Ok(()),
                }
            }
            result => result,
        }
    }

    /// 安装包不带 geo 数据，第一次启动内核前下载（docs/02-core.md §10.1）。失败时照常启动：
    /// 内核用到时会自己再下载，还是失败的话启动时的订阅回退会处理
    async fn ensure_geo(&self) {
        let inner = &self.inner;
        if let Err(e) = inner.geo.ensure().await {
            tracing::warn!("cannot download the geo data: {e}");
            let notice = Notice::new(NoticeLevel::Warning, "notice.geo_failed", e.to_string());
            let _ = inner.events.send(CoreEvent::Notice(notice));
        }
    }

    fn uses_profile(&self) -> bool {
        self.inner.runtime.current().is_some_and(|c| c.profile_uid.is_some())
    }

    /// 本次运行不用当前订阅。用户修好订阅或者切换订阅之后恢复。失败时返回原来的错误。
    async fn fall_back(&self, error: CoreError) -> Result<()> {
        let inner = &self.inner;
        tracing::warn!("the current profile cannot be used, continuing without it: {error}");
        let mut profiles = Profiles::clone(&inner.stores.profiles.get());
        profiles.current = None;
        let candidate = Candidate { profiles: Some(Arc::new(profiles)), ..Default::default() };
        if let Err(e) = inner.runtime.apply_candidate(candidate, || async { Ok(()) }).await {
            tracing::warn!("cannot fall back to a configuration without the profile: {e}");
            return Err(error);
        }
        let notice = Notice::new(NoticeLevel::Warning, "notice.profile_fallback", error.to_string());
        let _ = inner.events.send(CoreEvent::Notice(notice));
        Ok(())
    }

    /// 用户启动内核。记住这个选择，下次打开应用时恢复。
    pub fn start_core(&self) -> CoreTask<()> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let inner = &this.inner;
            this.remember_running(true).await;
            if inner.runtime.current().is_none() {
                inner.runtime.refresh().await?;
            }
            this.ensure_geo().await;
            inner.core.start().await
        })
    }

    /// 另一个用户占用服务时，用户确认后接管服务启动内核（docs/03-service.md §5）。同样记住启动的选择
    pub fn take_over_service(&self) -> CoreTask<()> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let inner = &this.inner;
            this.remember_running(true).await;
            if inner.runtime.current().is_none() {
                inner.runtime.refresh().await?;
            }
            this.ensure_geo().await;
            inner.core.take_over().await
        })
    }

    /// 用户停止内核。下次打开应用时也不启动。
    pub fn stop_core(&self) -> CoreTask<()> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            this.remember_running(false).await;
            this.inner.core.stop().await
        })
    }

    /// 重新生成配置并重启内核
    pub fn restart_core(&self) -> CoreTask<ApplyReport> {
        let runtime = self.inner.runtime.clone();
        CoreTask::spawn(&self.inner.rt, async move { runtime.restart_core().await })
    }

    /// 系统代理被反复修改、守护暂停之后，重新开始守护
    pub fn resume_sysproxy_guard(&self) -> CoreTask<()> {
        let sysproxy = self.inner.sysproxy.clone();
        CoreTask::spawn(&self.inner.rt, async move { sysproxy.resume_guard().await })
    }

    /// 检查本地是否已有指定渠道的可用内核
    pub fn has_core(&self, channel: cm_config::settings::CoreChannel) -> CoreTask<bool> {
        let upgrader = self.inner.upgrader.clone();
        CoreTask::spawn(&self.inner.rt, async move { Ok(upgrader.has_core(channel).await) })
    }

    /// 查询设置中所选渠道的最新内核版本
    pub fn check_core_update(&self) -> CoreTask<CoreUpdate> {
        let upgrader = self.inner.upgrader.clone();
        CoreTask::spawn(&self.inner.rt, async move { upgrader.check().await })
    }

    /// 查询指定渠道的最新内核版本
    pub fn check_core_update_for(&self, channel: cm_config::settings::CoreChannel) -> CoreTask<CoreUpdate> {
        let upgrader = self.inner.upgrader.clone();
        CoreTask::spawn(&self.inner.rt, async move { upgrader.check_channel(channel).await })
    }

    /// 下载并安装新内核，服务也在用时经管理员授权交给服务，这个渠道正在使用时重启内核。
    /// drop 返回的任务会取消下载
    pub fn upgrade_core(&self, update: CoreUpdate) -> CoreTask<Upgraded> {
        let upgrader = self.inner.upgrader.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, move |token| async move { upgrader.install(&update, &token).await })
    }

    pub fn upgrade_progress(&self) -> watch::Receiver<UpgradeProgress> {
        self.inner.upgrader.subscribe()
    }

    /// 手动检查应用更新（“关于”页），用户跳过的版本也照常返回
    pub fn check_app_update(&self) -> CoreTask<AppUpdate> {
        let updater = self.inner.updater.clone();
        CoreTask::spawn(&self.inner.rt, async move { updater.check().await })
    }

    /// 后台下载新版本安装包并校验 SHA-256。drop 返回的任务会取消下载
    pub fn download_app_update(&self, update: AppUpdate) -> CoreTask<DownloadedUpdate> {
        let updater = self.inner.updater.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, move |token| async move { updater.download(&update, &token).await })
    }

    pub fn app_update_progress(&self) -> watch::Receiver<AppUpdateProgress> {
        self.inner.updater.subscribe()
    }

    /// 定时检查不再提示这个版本，更新的版本照常提示
    pub fn skip_app_update(&self, version: String) -> CoreTask<()> {
        self.update_state(move |s| s.skipped_version = Some(version))
    }

    /// 内核工作目录中的 geo 数据
    pub fn geo_status(&self) -> CoreTask<Vec<GeoFileStatus>> {
        let geo = self.inner.geo.clone();
        CoreTask::spawn(&self.inner.rt, async move { geo.status().await })
    }

    /// 更新 geo 数据。内核在运行时让内核自己下载并重新加载（服务模式下更新的是服务那边的副本）；
    /// 否则由应用重新下载到内核工作目录，drop 返回的任务会取消下载
    pub fn update_geo(&self) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, move |token| async move {
            if inner.core.state().core.is_running() {
                return Ok(inner.core.client().update_geo().await?);
            }
            inner.geo.download(Scope::All, &token).await.map(drop)
        })
    }

    /// 导入本地的 geo 数据文件，返回写入的文件名。内核重启后才会用上
    pub fn import_geo(&self, paths: Vec<PathBuf>) -> CoreTask<Vec<&'static str>> {
        let geo = self.inner.geo.clone();
        CoreTask::spawn(&self.inner.rt, async move { geo.import(paths).await })
    }

    pub fn geo_progress(&self) -> watch::Receiver<GeoProgress> {
        self.inner.geo.subscribe()
    }

    /// 立即检查服务状态，服务刚变为可用时把内核切换过去
    pub fn check_service(&self) -> CoreTask<ServiceHealth> {
        let core = self.inner.core.clone();
        CoreTask::spawn(&self.inner.rt, async move { Ok(core.check_service().await) })
    }

    /// 这个构建带有服务程序，可以在应用里管理服务
    pub fn can_manage_service(&self) -> bool {
        self.inner.service_admin.as_ref().is_some_and(|admin| admin.program.is_file())
    }

    /// 以管理员身份安装、修复或卸载服务（docs/03-service.md §7）。安装和修复时交给服务设置中所选通道的内核和
    /// 内核工作目录中的 geo 数据，之后等服务可用。用户取消认证时返回 [`ErrorKind::Cancelled`]
    pub fn manage_service(&self, action: ServiceAction) -> CoreTask<ServiceOutcome> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let inner = &this.inner;
            let Some(admin) = &inner.service_admin else {
                return Err(CoreError::new(ErrorKind::Unsupported, "this build does not include the system service"));
            };
            let mut files = ServiceFiles::default();
            if action != ServiceAction::Uninstall {
                // 服务只在安装时拿到 geo 数据
                this.ensure_geo().await;
                let channel = inner.stores.settings.get().core.channel;
                let core = inner.locator.resolve(channel).await?;
                files = ServiceFiles { core: Some((channel, core.path)), geo: Some(inner.paths.mihomo_home()) };
            }
            let maintenance = inner.core.service_maintenance();
            match admin.run(action, files).await? {
                Ran::Manual(command) => {
                    maintenance.linger(MANUAL_MAINTENANCE);
                    Ok(ServiceOutcome::Manual { command })
                }
                Ran::Finished if action == ServiceAction::Uninstall => {
                    Ok(ServiceOutcome::Done(inner.core.check_service().await))
                }
                Ran::Finished => {
                    // 服务由 systemd / SCM 启动，要等一会才能连接
                    let deadline = tokio::time::Instant::now() + SERVICE_READY_TIMEOUT;
                    loop {
                        let health = inner.core.check_service().await;
                        if health == ServiceHealth::Ready || tokio::time::Instant::now() >= deadline {
                            return Ok(ServiceOutcome::Done(health));
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        })
    }

    async fn remember_running(&self, running: bool) {
        if let Err(e) = self.inner.stores.state.update(|s| s.running = running).await {
            tracing::warn!("cannot save the core state: {e}");
        }
    }

    /// 修改 settings.yaml，等副作用执行完才完成
    pub fn update_settings(&self, timing: Timing, f: impl FnOnce(&mut AppSettings) + Send + 'static) -> CoreTask<()> {
        let settings = self.inner.settings.clone();
        CoreTask::spawn(&self.inner.rt, async move { settings.update_settings(timing, f).await })
    }

    /// 修改 clash-base.yaml
    pub fn update_base(&self, timing: Timing, f: impl FnOnce(&mut Mapping) + Send + 'static) -> CoreTask<()> {
        let settings = self.inner.settings.clone();
        CoreTask::spawn(&self.inner.rt, async move { settings.update_base(timing, f).await })
    }

    /// 修改 dns.yaml
    pub fn update_dns(&self, timing: Timing, f: impl FnOnce(&mut DnsConfig) + Send + 'static) -> CoreTask<()> {
        let settings = self.inner.settings.clone();
        CoreTask::spawn(&self.inner.rt, async move { settings.update_dns(timing, f).await })
    }

    /// 用户手工编辑之后重新读取设置文件
    pub fn reload_settings(&self) -> CoreTask<()> {
        let settings = self.inner.settings.clone();
        CoreTask::spawn(&self.inner.rt, async move { settings.reload().await })
    }

    /// 切换出站模式（托盘、首页）
    pub fn set_mode(&self, mode: TunnelMode) -> CoreTask<()> {
        self.update_base(Timing::Immediate, move |base| {
            base.insert("mode".into(), mode.as_str().into());
        })
    }

    /// 修改 state.yaml（窗口位置、上次的页面等），没有副作用
    pub fn update_state(&self, f: impl FnOnce(&mut AppState) + Send + 'static) -> CoreTask<()> {
        let store = self.inner.stores.state.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            store.update(f).await?;
            Ok(())
        })
    }

    /// 编辑器的“保存前校验”：用未保存的内容生成配置并让内核检查，不下发
    pub fn check(&self, candidate: Candidate) -> CoreTask<RuntimeConfig> {
        let runtime = self.inner.runtime.clone();
        CoreTask::spawn(&self.inner.rt, async move { runtime.check(candidate).await })
    }

    /// 保存 PAC 脚本之前的检查：语法正确，并且定义了 `FindProxyForURL` 函数
    pub fn check_pac(&self, content: String) -> CoreTask<()> {
        CoreTask::spawn(&self.inner.rt, async move {
            tokio::task::spawn_blocking(move || check_pac(&content, &ScriptLimits::default()))
                .await?
                .map_err(|e| CoreError::with_source(ErrorKind::PacInvalid, e.to_string(), e))
        })
    }

    /// “测试”页：经内核的代理端口请求网站，返回收到响应头用的时间
    pub fn test_site(&self, url: String) -> CoreTask<DelayState> {
        let sites = self.inner.sites.clone();
        CoreTask::spawn(&self.inner.rt, async move { sites.test(&url).await })
    }

    /// “测试”页：经内核的代理端口检测流媒体 / AI 服务的解锁状态
    pub fn check_unlock(&self, service: UnlockService) -> CoreTask<UnlockResult> {
        let unlock = self.inner.unlock.clone();
        CoreTask::spawn(&self.inner.rt, async move { unlock.check(service).await })
    }

    /// 主页的 IP 信息：经内核的代理端口查询出口 IP 和它的位置
    pub fn ip_info(&self) -> CoreTask<IpInfo> {
        let sites = self.inner.sites.clone();
        CoreTask::spawn(&self.inner.rt, async move { sites.ip_info().await })
    }

    /// 代理组图标在本地缓存的文件，第一次用到时下载或解码
    pub fn group_icon(&self, icon: String) -> CoreTask<PathBuf> {
        let icons = self.inner.icons.clone();
        CoreTask::spawn(&self.inner.rt, async move { icons.get(&icon).await })
    }

    /// 直接调用控制器 API（规则、provider、DNS 缓存等没有单独服务的功能）。内核不在运行时返回 `CoreNotRunning`。
    pub fn call<T, F, Fut>(&self, f: F) -> CoreTask<T>
    where
        T: Send + 'static,
        F: FnOnce(MihomoClient) -> Fut,
        Fut: Future<Output = cm_mihomo::Result<T>> + Send + 'static,
    {
        let request = f(self.inner.core.client().clone());
        let state = self.inner.core.subscribe();
        CoreTask::spawn(&self.inner.rt, async move {
            if !state.borrow().core.is_running() {
                return Err(CoreError::new(ErrorKind::CoreNotRunning, "the core is not running"));
            }
            Ok(request.await?)
        })
    }

    /// 系统从睡眠中唤醒：之前的连接可能已经半开，延迟和 DNS 缓存也不再可信
    pub fn on_wake(&self) {
        let inner = &self.inner;
        inner.streams.reconnect();
        inner.proxies.delays().expire_all();
        inner.scheduler.reschedule();
        if !inner.core.state().core.is_running() {
            return;
        }
        inner.proxies.refresh().detach();
        let client = inner.core.client().clone();
        inner.rt.spawn(async move {
            if let Err(e) = client.flush_dns().await {
                tracing::debug!("cannot flush the DNS cache: {e}");
            }
        });
    }

    /// 退出应用前调用：写入尚未保存的节点选择，停止内核（StopHook 先恢复系统代理）。最多等 5 秒。
    pub fn shutdown(&self) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let work = async {
                inner.profiles.flush_selections().await;
                inner.core.shutdown().await;
            };
            if tokio::time::timeout(SHUTDOWN_TIMEOUT, work).await.is_err() {
                tracing::warn!("shutdown did not finish within {SHUTDOWN_TIMEOUT:?}");
            }
            Ok(())
        })
    }

    /// 界面相关的副作用（开机启动、热键、托盘等）由应用注册
    pub fn register_effects(&self, effects: Effects, handler: Arc<dyn EffectHandler>) {
        self.inner.settings.register(effects, handler);
    }

    pub fn settings(&self) -> watch::Receiver<Arc<AppSettings>> {
        self.inner.stores.settings.subscribe()
    }

    pub fn base(&self) -> watch::Receiver<Arc<ClashBase>> {
        self.inner.stores.base.subscribe()
    }

    pub fn dns(&self) -> watch::Receiver<Arc<DnsConfig>> {
        self.inner.stores.dns.subscribe()
    }

    pub fn app_state(&self) -> watch::Receiver<Arc<AppState>> {
        self.inner.stores.state.subscribe()
    }

    pub fn run_state(&self) -> watch::Receiver<Arc<RunState>> {
        self.inner.core.subscribe()
    }

    /// 内核正在用（或者下次启动时用）的配置
    pub fn runtime_config(&self) -> watch::Receiver<Option<Arc<RuntimeConfig>>> {
        self.inner.runtime.subscribe()
    }

    pub fn events(&self) -> broadcast::Receiver<CoreEvent> {
        self.inner.events.subscribe()
    }

    /// 内核最近的输出，启动失败时显示
    pub fn core_output(&self) -> Vec<String> {
        self.inner.output.tail()
    }

    pub fn profiles(&self) -> &ProfileService {
        &self.inner.profiles
    }

    pub fn proxies(&self) -> &ProxyService {
        &self.inner.proxies
    }

    pub fn streams(&self) -> &StreamHub {
        &self.inner.streams
    }

    pub fn sysproxy(&self) -> &SysProxyService {
        &self.inner.sysproxy
    }

    pub fn paths(&self) -> &AppPaths {
        &self.inner.paths
    }

    pub fn rt(&self) -> &Handle {
        &self.inner.rt
    }
}

/// 日志设置变化时调整级别和滚动限制
struct LoggingEffect {
    settings: Arc<ConfigStore<AppSettings>>,
    output: Arc<CoreOutput>,
}

impl EffectHandler for LoggingEffect {
    fn run(&self, _effect: Effects) -> BoxFuture<'_, Result<()>> {
        let settings = self.settings.get();
        logging::apply(&settings.logging);
        self.output.set_limits(Limits::from_settings(&settings.logging));
        Box::pin(std::future::ready(Ok(())))
    }
}

/// 同步读取所有配置文件。全局增强项的文件先于列表项创建。
fn load_stores(paths: &AppPaths) -> Result<(Stores, StartupReport)> {
    paths.ensure().map_err(|e| CoreError::from(e).context("creating the data directory"))?;
    let first_run = !paths.settings_file().exists() && !paths.profiles_file().exists();
    let mut loads = Vec::new();
    let stores = Stores {
        settings: load(paths.settings_file(), &mut loads),
        base: load(paths.clash_base_file(), &mut loads),
        dns: load(paths.dns_file(), &mut loads),
        profiles: load(paths.profiles_file(), &mut loads),
        state: load(paths.state_file(), &mut loads),
    };
    for item in Profiles::clone(&stores.profiles.get()).ensure_globals() {
        let path = paths.profile_file(&item.file);
        if !path.exists() {
            write_atomic(&path, item.kind.template().as_bytes(), false)
                .map_err(|e| CoreError::from(e).context(format!("creating {}", item.file)))?;
        }
    }
    Ok((stores, StartupReport { first_run, loads }))
}

fn load<T: Persist>(path: PathBuf, loads: &mut Vec<(PathBuf, LoadReport)>) -> Arc<ConfigStore<T>> {
    let (store, report) = ConfigStore::load(&path);
    let notable = report.source == LoadSource::Backup
        || !report.broken.is_empty()
        || !report.errors.is_empty()
        || report.migrated_from.is_some()
        || report.newer_version.is_some();
    if notable {
        loads.push((path, report));
    }
    Arc::new(store)
}

#[cfg(test)]
mod tests;
