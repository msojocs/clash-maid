//! 订阅管理（docs/05-profiles.md §3）：导入、更新、切换、删除、编辑，以及节点选择的记录。
//!
//! 同一个订阅的更新、保存、删除由每个 uid 一把锁串行；会影响当前配置的写入经过
//! [`RuntimeService::save`]，在运行时配置的锁里判断和提交。

pub mod download;
pub mod scheduler;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cm_config::enhance::ScriptTrial;
use cm_config::fs::{remove_if_exists, with_suffix, write_atomic};
use cm_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT, ProxyPool, SubscriptionUsage};
use cm_config::subscription::{self, MAX_BODY_BYTES};
use cm_config::{AppPaths, ConfigNames, ConfigStore, ProfileItem, ProfileKind, ProfileOption, Profiles, Uid, yaml};
use futures::StreamExt;
use parking_lot::Mutex;
use serde_yaml_ng::Value;
use tokio::runtime::Handle;
use tokio::sync::{OwnedMutexGuard, broadcast, mpsc, oneshot, watch};

use self::download::{CoreProxy, Downloaded, Downloader, Request, Strategy};
use crate::core::manager::{ApplyReport, ApplyStrategy, CoreManager};
use crate::error::{CoreError, ErrorKind, Result};
use crate::events::CoreEvent;
use crate::runtime::service::{Candidate, RuntimeService};
use crate::task::{CoreTask, cancellable};

/// 新导入的远程订阅没有指定、响应头也没有给出更新间隔时使用（分钟）
pub const DEFAULT_UPDATE_INTERVAL: u64 = 24 * 60;
/// “全部更新”同时下载的数量
const UPDATE_ALL_CONCURRENCY: usize = 2;
const SELECTION_DEBOUNCE: Duration = Duration::from_secs(1);

/// 序列增强的可视化编辑所需的内容
#[derive(Clone, Debug)]
pub struct SeqContext {
    /// 增强项文件的内容
    pub text: String,
    /// 订阅文件中原有的条目
    pub original: Vec<Value>,
    pub names: ConfigNames,
}

pub struct ProfileDeps {
    pub paths: AppPaths,
    pub profiles: Arc<ConfigStore<Profiles>>,
    pub runtime: RuntimeService,
    pub core: CoreManager,
    pub events: broadcast::Sender<CoreEvent>,
}

#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// 为空时依次使用 content-disposition 中的文件名、URL 的域名
    pub name: Option<String>,
    pub desc: Option<String>,
    /// 下载选项；其中的增强项字段会被新建的配套增强项覆盖
    pub option: ProfileOption,
    /// 导入后立即使用。还没有当前订阅时总会使用
    pub activate: bool,
}

#[derive(Clone, Debug)]
pub struct ImportOutcome {
    pub uid: Uid,
    /// 远程订阅下载时用的策略
    pub strategy: Option<Strategy>,
    /// 设为当前订阅的结果；没有设为当前订阅时为 None。失败不影响导入本身。
    pub activation: Option<Result<ApplyReport>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UpdateOptions {
    /// 优先使用的策略（例如“通过内核代理更新”）；None 时按订阅的选项
    pub strategy: Option<Strategy>,
    /// 由定时任务发起；界面据此决定要不要发系统通知
    pub scheduled: bool,
}

#[derive(Clone, Debug)]
pub struct UpdateOutcome {
    pub strategy: Strategy,
    /// 更新的是当前订阅时，新配置的应用结果
    pub applied: Option<ApplyReport>,
}

/// 订阅卡片上显示的运行期状态，不写盘
#[derive(Clone, Debug, Default)]
pub struct TaskStatus {
    pub running: bool,
    pub last_error: Option<CoreError>,
    pub last_strategy: Option<Strategy>,
}

/// “编辑信息”对话框的修改；`None` 表示不变
#[derive(Clone, Debug, Default)]
pub struct MetaPatch {
    pub name: Option<String>,
    pub desc: Option<Option<String>>,
    pub url: Option<String>,
    /// 增强项字段保持原样
    pub option: Option<ProfileOption>,
}

#[derive(Clone)]
pub struct ProfileService {
    inner: Arc<Inner>,
}

struct Inner {
    deps: ProfileDeps,
    rt: Handle,
    downloader: Downloader,
    locks: Mutex<HashMap<Uid, Arc<tokio::sync::Mutex<()>>>>,
    status: watch::Sender<Arc<HashMap<Uid, TaskStatus>>>,
    selections: mpsc::UnboundedSender<SelectionMsg>,
}

enum SelectionMsg {
    Record { uid: Uid, group: String, name: String },
    Flush(oneshot::Sender<()>),
}

impl ProfileService {
    pub fn new(rt: &Handle, deps: ProfileDeps) -> Self {
        let (selections, rx) = mpsc::unbounded_channel();
        rt.spawn(record_selections(deps.profiles.clone(), rx));
        let inner = Inner {
            deps,
            rt: rt.clone(),
            downloader: Downloader::new(),
            locks: Mutex::new(HashMap::new()),
            status: watch::Sender::new(Arc::default()),
            selections,
        };
        Self { inner: Arc::new(inner) }
    }

    pub fn get(&self) -> Arc<Profiles> {
        self.inner.deps.profiles.get()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Profiles>> {
        self.inner.deps.profiles.subscribe()
    }

    pub fn status(&self) -> watch::Receiver<Arc<HashMap<Uid, TaskStatus>>> {
        self.inner.status.subscribe()
    }

    /// 下载并新建远程订阅及其配套增强项。drop 返回的任务会取消下载。
    pub fn import_url(&self, url: String, opts: ImportOptions) -> CoreTask<ImportOutcome> {
        let inner = self.inner.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, |token| async move {
            cancellable(&token, inner.import_url(url, opts)).await
        })
    }

    /// 复制文件内容新建本地订阅，不保留对原文件的引用
    pub fn import_file(&self, path: PathBuf, opts: ImportOptions) -> CoreTask<ImportOutcome> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.import_file(path, opts).await })
    }

    /// 新建空白的本地订阅
    pub fn create_local(&self, opts: ImportOptions) -> CoreTask<ImportOutcome> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            let name = opts.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "Local".to_owned());
            let mut item = ProfileItem::new(ProfileKind::Local, name);
            item.updated = Some(now_secs());
            inner.add(item, opts, ProfileKind::Local.template().to_owned(), None).await
        })
    }

    /// 重新下载远程订阅。drop 返回的任务会取消下载。
    pub fn update(&self, uid: Uid, opts: UpdateOptions) -> CoreTask<UpdateOutcome> {
        let inner = self.inner.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, |token| async move { inner.update(uid, opts, token).await })
    }

    /// 更新所有远程订阅（包括关闭了自动更新的）
    pub fn update_all(&self) -> CoreTask<Vec<(Uid, Result<UpdateOutcome>)>> {
        let this = self.clone();
        CoreTask::spawn_cancellable(&self.inner.rt, |token| async move {
            let uids: Vec<Uid> = this
                .get()
                .items
                .iter()
                .filter(|i| i.kind == ProfileKind::Remote && i.url.is_some())
                .map(|i| i.uid.clone())
                .collect();
            let all = futures::stream::iter(uids)
                .map(|uid| {
                    let task = this.update(uid.clone(), UpdateOptions::default());
                    async move { (uid, task.await) }
                })
                .buffer_unordered(UPDATE_ALL_CONCURRENCY)
                .collect();
            cancellable(&token, async { Ok(all.await) }).await
        })
    }

    /// 切换当前订阅。新配置生成、校验或下发失败时不切换。
    pub fn set_current(&self, uid: Uid) -> CoreTask<ApplyReport> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.set_current(uid).await })
    }

    /// 删除订阅及其配套增强项和文件
    pub fn delete(&self, uid: Uid) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.delete(uid).await })
    }

    /// 按给定顺序排列，未列出的项排在后面
    pub fn reorder(&self, uids: Vec<Uid>) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move {
            inner.deps.profiles.update(|p| p.reorder(&uids)).await?;
            Ok(())
        })
    }

    pub fn patch_meta(&self, uid: Uid, patch: MetaPatch) -> CoreTask<()> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.patch_meta(uid, patch).await })
    }

    /// 设置指定订阅的链式代理节点（入口 → … → 出口）；不足 2 个节点时清除链式代理。
    /// 若该订阅为当前订阅，会先生成、校验并重载运行时配置，失败时不修改持久化数据。
    pub fn set_proxy_chain(&self, uid: Uid, nodes: Vec<String>) -> CoreTask<Option<ApplyReport>> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.set_proxy_chain(uid, nodes).await })
    }

    /// 设置指定订阅的集合代理（负载均衡 / 故障转移 / 自动测速）；不足 2 个节点时清除集合代理。
    /// 若该订阅为当前订阅，会先生成、校验并重载运行时配置，失败时不修改持久化数据。
    pub fn set_proxy_pool(&self, uid: Uid, pool: ProxyPool) -> CoreTask<Option<ApplyReport>> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.set_proxy_pool(uid, pool).await })
    }

    /// 文件内容；文件不存在时返回该类型的模板
    pub fn read_content(&self, uid: Uid) -> CoreTask<String> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.read(&inner.item(&uid)?).await })
    }

    /// 规则、节点、代理组增强项的可视化编辑（docs/05-profiles.md §7.2）需要的内容
    pub fn seq_context(&self, uid: Uid) -> CoreTask<SeqContext> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.seq_context(uid).await })
    }

    /// 编辑器保存。YAML 先做语法检查；文件属于当前配置时还要生成、校验、下发，失败则不保存。
    /// 返回值是下发的结果，文件不影响当前配置时为 None。
    pub fn save_content(&self, uid: Uid, text: String) -> CoreTask<Option<ApplyReport>> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.save_content(uid, text).await })
    }

    /// 脚本试运行（docs/05-profiles.md §7.1）：用绑定它的订阅生成、执行到这个脚本之前的配置运行 `code`，
    /// 全局脚本用当前订阅。不写文件，不影响内核。
    pub fn try_script(&self, uid: Uid, code: String) -> CoreTask<ScriptTrial> {
        let inner = self.inner.clone();
        CoreTask::spawn(&self.inner.rt, async move { inner.try_script(uid, code).await })
    }

    /// 记录用户在 Selector 组中的选择，记到内核正在用的订阅上。写盘有 1 秒防抖。
    pub fn record_selection(&self, group: impl Into<String>, name: impl Into<String>) {
        let Some(uid) = self.inner.deps.runtime.current().and_then(|c| c.profile_uid.clone()) else { return };
        let _ = self.inner.selections.send(SelectionMsg::Record { uid, group: group.into(), name: name.into() });
    }

    /// 立即写入尚未落盘的选择（退出前调用）
    pub async fn flush_selections(&self) {
        let (tx, rx) = oneshot::channel();
        if self.inner.selections.send(SelectionMsg::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

impl Inner {
    /// 文件不存在时返回该类型的初始内容
    async fn read(&self, item: &ProfileItem) -> Result<String> {
        let path = self.deps.paths.profile_file(&item.file);
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(item.kind.template().to_owned()),
            Err(e) => Err(CoreError::from(e).context(format!("reading {}", item.file))),
        }
    }

    fn item(&self, uid: &str) -> Result<ProfileItem> {
        self.deps
            .profiles
            .get()
            .find(uid)
            .cloned()
            .ok_or_else(|| CoreError::new(ErrorKind::ProfileNotFound, format!("profile {uid} does not exist")))
    }

    async fn lock(&self, uid: &Uid) -> OwnedMutexGuard<()> {
        let lock = self.locks.lock().entry(uid.clone()).or_default().clone();
        lock.lock_owned().await
    }

    fn set_status(&self, uid: &Uid, f: impl FnOnce(&mut TaskStatus)) {
        self.status.send_modify(|map| f(Arc::make_mut(map).entry(uid.clone()).or_default()));
    }

    /// 内核在运行时才能走内核代理
    fn core_proxy(&self) -> Option<CoreProxy> {
        if !self.deps.core.state().core.is_running() {
            return None;
        }
        CoreProxy::from_config(&*self.deps.runtime.current()?)
    }

    async fn download(&self, url: &str, option: &ProfileOption, strategy: Option<Strategy>) -> Result<Downloaded> {
        let preferred = strategy.unwrap_or(if option.self_proxy == Some(true) {
            Strategy::CoreProxy
        } else if option.with_proxy == Some(true) {
            Strategy::SystemProxy
        } else {
            Strategy::Direct
        });
        let request = Request {
            url,
            user_agent: option.user_agent.as_deref(),
            timeout: Duration::from_secs(option.timeout_seconds()),
            accept_invalid_certs: option.danger_accept_invalid_certs == Some(true),
            preferred,
            core_proxy: self.core_proxy(),
        };
        self.downloader.download(&request).await
    }

    async fn import_url(&self, url: String, opts: ImportOptions) -> Result<ImportOutcome> {
        let parsed = url::Url::parse(url.trim())
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .ok_or_else(|| CoreError::new(ErrorKind::Download, "the subscription URL must be an http(s) link"))?;
        let url = parsed.as_str().to_owned();
        let downloaded = self.download(&url, &opts.option, None).await?;
        check_body(&downloaded.text)?;

        let name = opts
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| downloaded.file_name.clone())
            .or_else(|| parsed.host_str().map(str::to_owned))
            .unwrap_or_else(|| "Remote".to_owned());
        let mut item = ProfileItem::new(ProfileKind::Remote, name);
        item.url = Some(url);
        item.option = opts.option.clone();
        if item.option.update_interval.is_none() {
            item.option.update_interval = Some(downloaded.update_interval.unwrap_or(DEFAULT_UPDATE_INTERVAL));
        }
        apply_download_meta(&mut item, downloaded.usage, downloaded.home.clone(), None);
        let strategy = downloaded.strategy;
        let mut outcome = self.add(item, opts, downloaded.text, Some(strategy)).await?;
        outcome.strategy = Some(strategy);
        self.set_status(&outcome.uid, |s| s.last_strategy = Some(strategy));
        Ok(outcome)
    }

    async fn import_file(&self, path: PathBuf, opts: ImportOptions) -> Result<ImportOutcome> {
        let text = read_limited(&path).await?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
        check_body(&text)?;
        let name = opts
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "Local".to_owned());
        let mut item = ProfileItem::new(ProfileKind::Local, name);
        item.updated = Some(now_secs());
        self.add(item, opts, text, None).await
    }

    /// 写入新订阅及配套增强项的文件，加入列表；需要时设为当前订阅
    async fn add(
        &self,
        mut item: ProfileItem,
        opts: ImportOptions,
        text: String,
        strategy: Option<Strategy>,
    ) -> Result<ImportOutcome> {
        item.desc = opts.desc.filter(|d| !d.trim().is_empty());
        let added = Profiles::default().add_with_companions(item);
        let uid = added[0].uid.clone();
        let files: Vec<(PathBuf, String)> = added
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let content = if i == 0 { text.clone() } else { item.kind.template().to_owned() };
                (self.deps.paths.profile_file(&item.file), content)
            })
            .collect();
        let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        // 列表引用这些文件之前先写好；加入列表失败时删掉
        let written = blocking(move || {
            for (path, content) in &files {
                write_atomic(path, content.as_bytes(), false)?;
            }
            Ok(())
        })
        .await;
        let result = match written {
            Ok(()) => self.deps.profiles.update(|p| p.items.extend(added)).await.map_err(CoreError::from),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            remove_files(paths).await;
            return Err(e.context("adding the profile"));
        }
        tracing::info!(%uid, "profile added");

        let activate = opts.activate || self.deps.profiles.get().current.is_none();
        let activation = if activate { Some(self.set_current(uid.clone()).await) } else { None };
        Ok(ImportOutcome { uid, strategy, activation })
    }

    async fn update(
        &self,
        uid: Uid,
        opts: UpdateOptions,
        token: tokio_util::sync::CancellationToken,
    ) -> Result<UpdateOutcome> {
        let _guard = self.lock(&uid).await;
        self.set_status(&uid, |s| s.running = true);
        let _ = self.deps.events.send(CoreEvent::ProfileTaskStarted { uid: uid.clone() });
        let result = cancellable(&token, self.update_locked(&uid, opts)).await;
        self.set_status(&uid, |s| {
            s.running = false;
            match &result {
                Ok(outcome) => {
                    s.last_error = None;
                    s.last_strategy = Some(outcome.strategy);
                }
                // 取消不算失败，保留上次的状态
                Err(e) if e.is_cancelled() => {}
                Err(e) => s.last_error = Some(e.clone()),
            }
        });
        let _ = self.deps.events.send(CoreEvent::ProfileTaskFinished {
            uid: uid.clone(),
            scheduled: opts.scheduled,
            result: result.as_ref().map(drop).map_err(Clone::clone),
        });
        result
    }

    async fn update_locked(&self, uid: &Uid, opts: UpdateOptions) -> Result<UpdateOutcome> {
        let item = self.item(uid)?;
        let url = match (&item.kind, &item.url) {
            (ProfileKind::Remote, Some(url)) => url.clone(),
            _ => return Err(CoreError::new(ErrorKind::Unsupported, format!("{} is not a remote profile", item.name))),
        };
        let downloaded = self.download(&url, &item.option, opts.strategy).await?;
        check_body(&downloaded.text)?;

        let path = self.deps.paths.profile_file(&item.file);
        let text = downloaded.text;
        let candidate = Candidate { texts: HashMap::from([(uid.clone(), text.clone())]), ..Default::default() };
        let (usage, home, interval) = (downloaded.usage, downloaded.home, downloaded.update_interval);
        let store = &self.deps.profiles;
        let commit = || async move {
            write_with_prev(&path, text).await?;
            let saved = store
                .update(|p| {
                    if let Some(item) = p.find_mut(uid) {
                        apply_download_meta(item, usage, home, interval);
                    }
                })
                .await;
            if let Err(e) = saved {
                restore_prev(&path).await;
                return Err(CoreError::from(e));
            }
            Ok(())
        };
        let affects = |p: &Profiles| p.current.as_ref() == Some(uid);
        let ((), applied) = self
            .deps
            .runtime
            .save(candidate, affects, commit)
            .await
            .map_err(|e| e.context(format!("updating profile {}", item.name)))?;
        tracing::info!(%uid, strategy = %downloaded.strategy, "profile updated");
        Ok(UpdateOutcome { strategy: downloaded.strategy, applied })
    }

    async fn set_current(&self, uid: Uid) -> Result<ApplyReport> {
        let profiles = self.deps.profiles.get();
        let item = self.item(&uid)?;
        if !item.kind.is_profile() {
            return Err(CoreError::new(ErrorKind::Unsupported, format!("{} cannot be used as a profile", item.name)));
        }
        if profiles.current.as_ref() == Some(&uid) {
            return Ok(ApplyReport { strategy: ApplyStrategy::Noop, warnings: Vec::new(), discarded_keys: Vec::new() });
        }
        let mut candidate = Profiles::clone(&profiles);
        candidate.current = Some(uid.clone());
        let store = &self.deps.profiles;
        let commit = || async {
            store.update(|p| p.current = Some(uid.clone())).await?;
            Ok(())
        };
        let candidate = Candidate { profiles: Some(Arc::new(candidate)), ..Default::default() };
        let ((), report) = self
            .deps
            .runtime
            .apply_candidate(candidate, commit)
            .await
            .map_err(|e| e.context(format!("switching to {}", item.name)))?;
        tracing::info!(%uid, strategy = ?report.strategy, "current profile changed");
        Ok(report)
    }

    async fn delete(&self, uid: Uid) -> Result<()> {
        let _guard = self.lock(&uid).await;
        let (_, removed) = self
            .deps
            .profiles
            .try_update(|p| {
                if p.find(&uid).is_none() {
                    return Err(CoreError::new(ErrorKind::ProfileNotFound, format!("profile {uid} does not exist")));
                }
                if in_current_chain(p, &uid) {
                    return Err(CoreError::new(ErrorKind::ProfileInUse, "the item is used by the current profile"));
                }
                p.remove(&uid).map_err(|e| CoreError::new(ErrorKind::ProfileInUse, e))
            })
            .await?;
        let mut files = Vec::new();
        for item in &removed {
            let path = self.deps.paths.profile_file(&item.file);
            files.extend([with_suffix(&path, ".prev"), with_suffix(&path, ".bak")]);
            files.push(path);
        }
        remove_files(files).await;
        {
            let mut locks = self.locks.lock();
            for item in &removed {
                // 正在等待这把锁的操作会发现订阅已经不存在
                locks.remove(&item.uid);
            }
        }
        self.status.send_modify(|map| {
            let map = Arc::make_mut(map);
            for item in &removed {
                map.remove(&item.uid);
            }
        });
        tracing::info!(%uid, items = removed.len(), "profile deleted");
        Ok(())
    }

    async fn patch_meta(&self, uid: Uid, patch: MetaPatch) -> Result<()> {
        if let Some(url) = &patch.url {
            url::Url::parse(url)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .ok_or_else(|| CoreError::new(ErrorKind::Download, "the subscription URL must be an http(s) link"))?;
        }
        let renamed = patch.name.is_some();
        let (change, ()) = self
            .deps
            .profiles
            .try_update(|p| {
                let item = p.find_mut(&uid).ok_or_else(|| {
                    CoreError::new(ErrorKind::ProfileNotFound, format!("profile {uid} does not exist"))
                })?;
                if let Some(name) = patch.name {
                    item.name = name;
                }
                if let Some(desc) = patch.desc {
                    item.desc = desc;
                }
                if let Some(url) = patch.url {
                    item.url = Some(url);
                }
                if let Some(mut option) = patch.option {
                    for kind in ProfileKind::ENHANCEMENTS {
                        if let (Some(slot), Some(old)) = (option.slot_mut(&kind), item.option.slot(&kind)) {
                            *slot = old.clone();
                        }
                    }
                    item.option = option;
                }
                Ok::<_, CoreError>(())
            })
            .await?;
        // 订阅名会传给脚本，当前订阅改名后重新生成
        if renamed
            && !change.is_noop()
            && change.new.current.as_ref() == Some(&uid)
            && let Err(e) = self.deps.runtime.refresh().await
        {
            tracing::warn!("cannot apply the renamed profile: {e}");
        }
        Ok(())
    }

    async fn set_proxy_chain(&self, uid: Uid, nodes: Vec<String>) -> Result<Option<ApplyReport>> {
        let _guard = self.lock(&uid).await;
        let item = self.item(&uid)?;
        if !item.kind.is_profile() {
            return Err(CoreError::new(
                ErrorKind::Unsupported,
                format!("{} cannot configure a proxy chain", item.name),
            ));
        }
        let mut candidate_profiles = Profiles::clone(&self.deps.profiles.get());
        let Some(slot) = candidate_profiles.find_mut(&uid) else {
            return Err(CoreError::new(ErrorKind::ProfileNotFound, format!("profile {uid} does not exist")));
        };
        slot.set_proxy_chain(nodes);
        let normalized = slot.proxy_chain.clone();
        if item.proxy_chain == normalized {
            return Ok(None);
        }
        let candidate = Candidate { profiles: Some(Arc::new(candidate_profiles)), ..Default::default() };
        let store = &self.deps.profiles;
        let commit_uid = uid.clone();
        let saved_chain = normalized.clone();
        let commit = || async move {
            store
                .update(|p| {
                    if let Some(item) = p.find_mut(&commit_uid) {
                        item.proxy_chain = saved_chain;
                    }
                })
                .await?;
            Ok(())
        };
        let ((), report) = self
            .deps
            .runtime
            .save(candidate, |p| p.current.as_ref() == Some(&uid), commit)
            .await
            .map_err(|e| e.context(format!("updating proxy chain for {}", item.name)))?;
        tracing::info!(%uid, hops = normalized.len(), "proxy chain updated");
        Ok(report)
    }

    async fn set_proxy_pool(&self, uid: Uid, pool: ProxyPool) -> Result<Option<ApplyReport>> {
        let _guard = self.lock(&uid).await;
        let item = self.item(&uid)?;
        if !item.kind.is_profile() {
            return Err(CoreError::new(ErrorKind::Unsupported, format!("{} cannot configure a proxy pool", item.name)));
        }
        let mut candidate_profiles = Profiles::clone(&self.deps.profiles.get());
        let Some(slot) = candidate_profiles.find_mut(&uid) else {
            return Err(CoreError::new(ErrorKind::ProfileNotFound, format!("profile {uid} does not exist")));
        };
        slot.set_proxy_pool(pool);
        let normalized = slot.proxy_pool.clone();
        if item.proxy_pool == normalized {
            return Ok(None);
        }
        let candidate = Candidate { profiles: Some(Arc::new(candidate_profiles)), ..Default::default() };
        let store = &self.deps.profiles;
        let commit_uid = uid.clone();
        let saved_pool = normalized.clone();
        let commit = || async move {
            store
                .update(|p| {
                    if let Some(item) = p.find_mut(&commit_uid) {
                        item.proxy_pool = saved_pool;
                    }
                })
                .await?;
            Ok(())
        };
        let ((), report) = self
            .deps
            .runtime
            .save(candidate, |p| p.current.as_ref() == Some(&uid), commit)
            .await
            .map_err(|e| e.context(format!("updating proxy pool for {}", item.name)))?;
        tracing::info!(%uid, mode = normalized.mode.as_str(), nodes = normalized.nodes.len(), "proxy pool updated");
        Ok(report)
    }

    async fn save_content(&self, uid: Uid, text: String) -> Result<Option<ApplyReport>> {
        let _guard = self.lock(&uid).await;
        let item = self.item(&uid)?;
        if item.kind != ProfileKind::Script {
            yaml::parse_mapping(&text).map_err(|e| {
                CoreError::new(ErrorKind::ProfileInvalid, format!("{} is not valid YAML: {e}", item.name))
            })?;
        }
        let path = self.deps.paths.profile_file(&item.file);
        let candidate = Candidate { texts: HashMap::from([(uid.clone(), text.clone())]), ..Default::default() };
        let commit = || async move { blocking(move || Ok(write_atomic(&path, text.as_bytes(), false)?)).await };
        let ((), report) = self.deps.runtime.save(candidate, |p| in_current_chain(p, &uid), commit).await?;
        Ok(report)
    }

    async fn seq_context(&self, uid: Uid) -> Result<SeqContext> {
        let item = self.item(&uid)?;
        let key = seq_key(&item.kind).ok_or_else(|| {
            CoreError::new(ErrorKind::ProfileInvalid, format!("{} is not a rules, proxies or groups file", item.name))
        })?;
        let mut profiles = self.deps.profiles.get();
        let owner = self.owner(&profiles, &item)?;
        let text = self.read(&item).await?;
        let config = yaml::parse_mapping(&self.read(&owner).await?)
            .map_err(|e| CoreError::new(ErrorKind::ProfileInvalid, e.to_string()).context(owner.name.clone()))?;
        let original = config.get(key).and_then(Value::as_sequence).cloned().unwrap_or_default();
        // 名字取自用这个订阅生成的配置，其他增强项的修改也算在内
        Arc::make_mut(&mut profiles).current = Some(owner.uid);
        let runtime = self.deps.runtime.preview(Candidate { profiles: Some(profiles), ..Default::default() }).await?;
        Ok(SeqContext { text, original, names: ConfigNames::of(&runtime.config) })
    }

    /// 绑定了这个增强项的订阅
    fn owner(&self, profiles: &Profiles, item: &ProfileItem) -> Result<ProfileItem> {
        profiles
            .items
            .iter()
            .find(|p| p.kind.is_profile() && p.option.chain().any(|(_, u)| *u == item.uid))
            .cloned()
            .ok_or_else(|| {
                CoreError::new(ErrorKind::ProfileNotFound, format!("{} is not used by any profile", item.name))
            })
    }

    async fn try_script(&self, uid: Uid, code: String) -> Result<ScriptTrial> {
        let item = self.item(&uid)?;
        if item.kind != ProfileKind::Script {
            return Err(CoreError::new(ErrorKind::ProfileInvalid, format!("{} is not a script", item.name)));
        }
        let mut profiles = self.deps.profiles.get();
        if uid != GLOBAL_SCRIPT {
            let owner = self.owner(&profiles, &item)?;
            Arc::make_mut(&mut profiles).current = Some(owner.uid);
        }
        let candidate = Candidate { profiles: Some(profiles), texts: HashMap::from([(uid.clone(), code)]) };
        self.deps
            .runtime
            .try_script(candidate, uid)
            .await?
            .ok_or_else(|| CoreError::internal(format!("{} is not in the enhancement chain", item.name)))
    }
}

/// 序列增强在订阅文件中对应的键
fn seq_key(kind: &ProfileKind) -> Option<&'static str> {
    match kind {
        ProfileKind::Rules => Some("rules"),
        ProfileKind::Proxies => Some("proxies"),
        ProfileKind::Groups => Some("proxy-groups"),
        _ => None,
    }
}

/// 订阅本身、它绑定的增强项，以及两个全局增强都会进入运行时配置
fn in_current_chain(profiles: &Profiles, uid: &str) -> bool {
    if uid == GLOBAL_MERGE || uid == GLOBAL_SCRIPT {
        return true;
    }
    profiles.current_item().is_some_and(|item| item.uid == uid || item.option.chain().any(|(_, u)| u == uid))
}

fn check_body(text: &str) -> Result<()> {
    subscription::parse_body(text).map(drop).map_err(|e| CoreError::new(ErrorKind::ProfileInvalid, e.to_string()))
}

fn apply_download_meta(
    item: &mut ProfileItem,
    usage: Option<SubscriptionUsage>,
    home: Option<String>,
    interval: Option<u64>,
) {
    item.updated = Some(now_secs());
    if usage.is_some() {
        item.extra = usage;
    }
    if home.is_some() {
        item.home = home;
    }
    // 响应头给出的间隔只在用户没有设置时采用
    if item.option.update_interval.is_none() {
        item.option.update_interval = interval;
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

async fn blocking<R: Send + 'static>(f: impl FnOnce() -> Result<R> + Send + 'static) -> Result<R> {
    tokio::task::spawn_blocking(f).await?
}

async fn read_limited(path: &Path) -> Result<String> {
    let path = path.to_owned();
    blocking(move || {
        let len = std::fs::metadata(&path)?.len();
        if len > MAX_BODY_BYTES as u64 {
            return Err(CoreError::new(
                ErrorKind::ProfileInvalid,
                format!("the file is larger than {} MiB", MAX_BODY_BYTES >> 20),
            ));
        }
        let bytes = std::fs::read(&path)?;
        String::from_utf8(bytes).map_err(|_| CoreError::new(ErrorKind::ProfileInvalid, "the file is not UTF-8 text"))
    })
    .await
}

/// 写入新内容，旧内容保留为 `<file>.prev`
async fn write_with_prev(path: &Path, text: String) -> Result<()> {
    let path = path.to_owned();
    blocking(move || {
        let prev = with_suffix(&path, ".prev");
        match std::fs::copy(&path, &prev) {
            Ok(_) => {}
            // 第一次下载失败过的订阅没有文件
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => remove_if_exists(&prev)?,
            Err(e) => return Err(e.into()),
        }
        write_atomic(&path, text.as_bytes(), false)?;
        Ok(())
    })
    .await
}

/// 撤销 [`write_with_prev`]
async fn restore_prev(path: &Path) {
    let path = path.to_owned();
    let result = blocking(move || {
        let prev = with_suffix(&path, ".prev");
        match std::fs::read(&prev) {
            Ok(old) => write_atomic(&path, &old, false)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => remove_if_exists(&path)?,
            Err(e) => return Err(e.into()),
        }
        Ok(())
    })
    .await;
    if let Err(e) = result {
        tracing::error!("cannot restore the previous profile file: {e}");
    }
}

async fn remove_files(paths: Vec<PathBuf>) {
    let _ = blocking(move || {
        for path in paths {
            if let Err(e) = remove_if_exists(&path) {
                tracing::warn!(path = %path.display(), "cannot remove: {e}");
            }
        }
        Ok(())
    })
    .await;
}

/// 合并 1 秒内的选择，一次写盘。订阅被删除时丢弃它的记录。
async fn record_selections(store: Arc<ConfigStore<Profiles>>, mut rx: mpsc::UnboundedReceiver<SelectionMsg>) {
    let mut pending: Vec<(Uid, String, String)> = Vec::new();
    loop {
        let message = if pending.is_empty() {
            rx.recv().await
        } else {
            match tokio::time::timeout(SELECTION_DEBOUNCE, rx.recv()).await {
                Ok(message) => message,
                Err(_) => {
                    write_selections(&store, std::mem::take(&mut pending)).await;
                    continue;
                }
            }
        };
        match message {
            Some(SelectionMsg::Record { uid, group, name }) => pending.push((uid, group, name)),
            Some(SelectionMsg::Flush(done)) => {
                write_selections(&store, std::mem::take(&mut pending)).await;
                let _ = done.send(());
            }
            None => {
                write_selections(&store, pending).await;
                return;
            }
        }
    }
}

async fn write_selections(store: &ConfigStore<Profiles>, pending: Vec<(Uid, String, String)>) {
    if pending.is_empty() {
        return;
    }
    let result = store
        .update(|p| {
            for (uid, group, name) in &pending {
                if let Some(item) = p.find_mut(uid) {
                    item.set_selected(group, name);
                }
            }
        })
        .await;
    if let Err(e) = result {
        tracing::warn!("cannot save the proxy selections: {e}");
    }
}

#[cfg(test)]
pub(crate) mod tests;
