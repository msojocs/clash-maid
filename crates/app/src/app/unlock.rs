//! “测试”页的解锁检测结果（docs/06-ui.md §4）：按服务记下最近一次检测的状态与时间，离开页面再回来还在。

use std::collections::{HashMap, HashSet};

use cg_core::unlock::{UnlockResult, UnlockService, UnlockStatus};
use gpui_kit::{App, AppContext as _, Context, Entity};

use crate::app::{self, notify};

#[derive(Default)]
pub struct UnlockModel {
    results: HashMap<UnlockService, UnlockResult>,
    /// 由“全部检测”发起、尚未完成的服务；单独检测某一项时不计入
    all_pending: HashSet<UnlockService>,
}

impl UnlockModel {
    pub fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self::default())
    }

    pub fn result(&self, service: UnlockService) -> Option<&UnlockResult> {
        self.results.get(&service)
    }

    /// “全部检测”正在进行；单独检测单个项目时返回 false
    pub fn is_testing_all(&self) -> bool {
        !self.all_pending.is_empty()
    }

    pub fn is_service_testing(&self, service: UnlockService) -> bool {
        self.results.get(&service).is_some_and(|r| r.status == UnlockStatus::Testing)
    }

    /// 正在检测的服务不重复发起
    pub fn check(&mut self, service: UnlockService, cx: &mut Context<Self>) {
        if self.is_service_testing(service) {
            return;
        }
        self.results.insert(service, UnlockResult::testing());
        cx.notify();
        let task = app::core(cx).check_unlock(service);
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(result) => result,
                Err(e) => {
                    UnlockResult::completed(UnlockStatus::Failed(format!("{}: {}", notify::error_title(&e), e.detail)))
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.results.insert(service, result);
                this.all_pending.remove(&service);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn check_all(&mut self, cx: &mut Context<Self>) {
        for service in UnlockService::ALL {
            self.all_pending.insert(service);
            self.check(service, cx);
        }
        cx.notify();
    }
}
