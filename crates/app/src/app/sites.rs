//! “测试”页的结果（docs/06-ui.md §4）：按网址记下最近一次测试的结果，离开页面再回来还在。

use std::collections::HashMap;

use cg_core::proxies::DelayState;
use gpui_kit::{App, AppContext as _, Context, Entity};

use crate::app::{self, notify};

#[derive(Default)]
pub struct SitesModel {
    results: HashMap<String, DelayState>,
}

impl SitesModel {
    pub fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self::default())
    }

    pub fn result(&self, url: &str) -> Option<&DelayState> {
        self.results.get(url)
    }

    pub fn is_testing(&self) -> bool {
        self.results.values().any(|r| *r == DelayState::Testing)
    }

    /// 正在测试的网址不重复发起
    pub fn test(&mut self, url: String, cx: &mut Context<Self>) {
        if self.results.get(&url) == Some(&DelayState::Testing) {
            return;
        }
        self.results.insert(url.clone(), DelayState::Testing);
        cx.notify();
        let task = app::core(cx).test_site(url.clone());
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(result) => result,
                Err(e) => DelayState::Failed(format!("{}: {}", notify::error_title(&e), e.detail)),
            };
            let _ = this.update(cx, |this, cx| {
                this.results.insert(url, result);
                cx.notify();
            });
        })
        .detach();
    }
}
