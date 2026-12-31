//! 内核升级的界面状态（docs/02-core.md §10）。放在全局而不是设置页里，关闭窗口不会打断下载

use std::rc::Rc;

use cm_config::settings::CoreChannel;
use cm_core::AppCore;
use cm_core::core::upgrade::{CoreUpdate, UpgradeProgress, Upgraded};
use cm_core::settings::Timing;
use gpui_kit::{App, AppContext as _, Context, Entity, Task};
use rust_i18n::t;

use crate::app::notify;
use crate::app::service::{ManualPrompt, show_manual};
use crate::command::Command;

pub struct CoreUpgrade {
    core: AppCore,
    progress: UpgradeProgress,
    /// 最近一次检查的结果
    update: Option<CoreUpdate>,
    /// 正在检查或升级。drop 会取消下载
    task: Option<Task<()>>,
}

impl CoreUpgrade {
    pub fn new(core: &AppCore, cx: &mut App) -> Entity<Self> {
        let mut rx = core.upgrade_progress();
        let progress = rx.borrow_and_update().clone();
        let entity = cx.new(|_| Self { core: core.clone(), progress, update: None, task: None });
        let weak = entity.downgrade();
        cx.spawn(async move |cx| {
            while rx.changed().await.is_ok() {
                let progress = rx.borrow_and_update().clone();
                let updated = weak.update(cx, |this, cx| {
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

    pub fn progress(&self) -> &UpgradeProgress {
        &self.progress
    }

    /// 最近一次检查的结果，只在渠道与检查时相同时有效
    pub fn update(&self) -> Option<&CoreUpdate> {
        self.update.as_ref()
    }

    /// 取消之后后台还要一会儿才停下，以进度为准
    pub fn busy(&self) -> bool {
        self.task.is_some() || self.progress != UpgradeProgress::Idle
    }

    pub fn check(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let task = self.core.check_core_update();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(update) => {
                        if !update.available() {
                            notify::success(t!("settings.core.up_to_date", version = update.latest), cx);
                        }
                        this.update = Some(update);
                    }
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn install(&mut self, cx: &mut Context<Self>) {
        let Some(update) = self.update.clone().filter(CoreUpdate::available) else { return };
        if self.busy() {
            return;
        }
        let task = self.core.upgrade_core(update.clone());
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(Upgraded::Done) => {
                        this.update = None;
                        notify::success(t!("settings.core.upgraded", version = update.latest), cx);
                    }
                    // 用户副本已经换好；服务那边等用户在终端里完成，之后重启内核
                    Ok(Upgraded::Manual { command }) => {
                        this.update = None;
                        let prompt = ManualPrompt {
                            description: t!("settings.core.upgrade_manual_desc").into(),
                            ok: t!("settings.core.restart").into(),
                            on_ok: Rc::new(|cx: &mut App| crate::app::run(Command::RestartCore, cx)),
                        };
                        show_manual(command, prompt, cx);
                    }
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 切换内核渠道：本地已有该渠道内核时直接切换；否则保持当前内核运行先下载安装，完成后再切换
    pub fn switch_channel(&mut self, channel: CoreChannel, cx: &mut Context<Self>) {
        if self.busy() || crate::models::settings(cx).core.channel == channel {
            return;
        }
        let core = self.core.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let has_local = core.has_core(channel).await.unwrap_or(false);
            if has_local {
                let _ = this.update(cx, |this, cx| {
                    this.task = None;
                    crate::models::update_settings(cx, Timing::Immediate, move |s| s.core.channel = channel);
                    cx.notify();
                });
                return;
            }
            let update = match core.check_core_update_for(channel).await {
                Ok(update) => update,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.task = None;
                        if !e.is_cancelled() {
                            notify::core_error(&e, cx);
                        }
                        cx.notify();
                    });
                    return;
                }
            };
            let result = core.upgrade_core(update.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(Upgraded::Done) => {
                        this.update = None;
                        crate::models::update_settings(cx, Timing::Immediate, move |s| s.core.channel = channel);
                        notify::success(t!("settings.core.upgraded", version = update.latest), cx);
                    }
                    Ok(Upgraded::Manual { command }) => {
                        this.update = None;
                        let prompt = ManualPrompt {
                            description: t!("settings.core.upgrade_manual_desc").into(),
                            ok: t!("settings.core.restart").into(),
                            on_ok: Rc::new(move |cx: &mut App| {
                                crate::models::update_settings(cx, Timing::Immediate, move |s| {
                                    s.core.channel = channel
                                });
                            }),
                        };
                        show_manual(command, prompt, cx);
                    }
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => notify::core_error(&e, cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// 只在下载期间有效；替换文件之后升级不再响应取消
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if matches!(self.progress, UpgradeProgress::Downloading { .. }) {
            tracing::info!("cancelling the core upgrade");
            self.task = None;
            cx.notify();
        }
    }
}
