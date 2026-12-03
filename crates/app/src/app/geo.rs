//! Geo 数据的界面状态（docs/02-core.md §10.1）。放在全局：启动内核前的下载在侧栏、首页和设置页都能看到

use std::path::PathBuf;
use std::time::SystemTime;

use cg_core::AppCore;
use cg_core::core::manager::{CoreState, RunMode};
use cg_core::geo::{GeoFileStatus, GeoProgress};
use gpui_kit::{App, AppContext as _, Context, Entity, PathPromptOptions, Task};
use rust_i18n::t;

use crate::app::{self, notify};

pub struct GeoModel {
    core: AppCore,
    progress: GeoProgress,
    /// 内核工作目录中的文件，读取之前为空
    status: Vec<GeoFileStatus>,
    /// 正在更新或导入。drop 会取消应用这边的下载
    task: Option<Task<()>>,
    _refresh: Option<Task<()>>,
}

impl GeoModel {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        let mut rx = core.geo_progress();
        let progress = rx.borrow_and_update().clone();
        let entity = cx.new(|cx| {
            let mut this = Self { core: core.clone(), progress, status: Vec::new(), task: None, _refresh: None };
            this.refresh(cx);
            this
        });
        let weak = entity.downgrade();
        cx.spawn(async move |cx| {
            while rx.changed().await.is_ok() {
                let progress = rx.borrow_and_update().clone();
                let updated = weak.update(cx, |this, cx| {
                    // 下载或导入结束，包括启动内核前的下载
                    if progress == GeoProgress::Idle {
                        this.refresh(cx);
                    }
                    this.progress = progress;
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

    pub fn progress(&self) -> &GeoProgress {
        &self.progress
    }

    pub fn status(&self) -> &[GeoFileStatus] {
        &self.status
    }

    /// 取消之后后台还要一会儿才停下，以进度为准
    pub fn busy(&self) -> bool {
        self.task.is_some() || self.progress != GeoProgress::Idle
    }

    /// 只有用户要求的下载可以取消，启动内核前的下载不行
    pub fn cancellable(&self) -> bool {
        self.task.is_some() && matches!(self.progress, GeoProgress::Downloading { .. })
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let task = self.core.geo_status();
        self._refresh = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(status) => this.status = status,
                    Err(e) => tracing::warn!("cannot read the geo data: {e}"),
                }
                cx.notify();
            });
        }));
    }

    /// 内核在运行时由内核下载，否则由应用下载
    pub fn update_all(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let task = self.core.update_geo();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                this.refresh(cx);
                match result {
                    Ok(()) => notify::success(t!("settings.core.geo_updated"), cx),
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.cancellable() {
            tracing::info!("cancelling the geo data download");
            self.task = None;
            cx.notify();
        }
    }

    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t!("settings.core.geo_pick").into()),
        });
        cx.spawn(async move |this, cx| match picked.await {
            Ok(Ok(Some(paths))) => {
                let _ = this.update(cx, |this, cx| this.import(paths, cx));
            }
            // Linux 上没有可用的文件选择门户时会失败
            Ok(Err(e)) => {
                tracing::warn!("file dialog failed: {e:#}");
                cx.update(|cx| notify::warning(t!("profiles.file_dialog_failed"), cx));
            }
            _ => {}
        })
        .detach();
    }

    fn import(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.busy() || paths.is_empty() {
            return;
        }
        let task = self.core.import_geo(paths);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                this.refresh(cx);
                match result {
                    Ok(files) => notify::success(imported_message(&files.join(", "), cx), cx),
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

/// 内核启动时才读取 geo 数据；服务运行的内核用服务那边的副本
fn imported_message(files: &str, cx: &App) -> String {
    let run = app::models(cx).run.read(cx).get();
    match &run.core {
        CoreState::Running { mode: RunMode::Service, .. } | CoreState::Reloading { mode: RunMode::Service } => {
            t!("settings.core.geo_imported_service", files = files)
        }
        core if core.is_running() => t!("settings.core.geo_imported_restart", files = files),
        _ => t!("settings.core.geo_imported", files = files),
    }
    .into_owned()
}

/// 最早的文件的修改时间；缺少文件时为 None
pub fn oldest(status: &[GeoFileStatus]) -> Option<SystemTime> {
    status.iter().map(|s| s.present.map(|(_, modified)| modified)).collect::<Option<Vec<_>>>()?.into_iter().min()
}
