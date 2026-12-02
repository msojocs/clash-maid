//! 代理组图标（docs/06-ui.md §4）：用到时请内核层准备好本地文件。失败的本次运行不再重试。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Context, Entity};

use crate::app;

enum IconState {
    Loading,
    Ready(Arc<Path>),
    Failed,
}

#[derive(Default)]
pub struct IconsModel {
    /// 组的 `icon` → 状态
    icons: HashMap<String, IconState>,
}

impl IconsModel {
    pub fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self::default())
    }

    /// 准备好了的图标文件
    pub fn path(&self, icon: &str) -> Option<Arc<Path>> {
        match self.icons.get(icon) {
            Some(IconState::Ready(path)) => Some(path.clone()),
            _ => None,
        }
    }

    /// 没准备过的开始准备，好了以后通知
    pub fn load<'a>(&mut self, icons: impl IntoIterator<Item = &'a str>, cx: &mut Context<Self>) {
        for icon in icons {
            if self.icons.contains_key(icon) {
                continue;
            }
            self.icons.insert(icon.to_owned(), IconState::Loading);
            let task = app::core(cx).group_icon(icon.to_owned());
            let icon = icon.to_owned();
            cx.spawn(async move |this, cx| {
                let state = match task.await {
                    Ok(path) => IconState::Ready(path.into()),
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to load a group icon");
                        IconState::Failed
                    }
                };
                let _ = this.update(cx, |this, cx| {
                    this.icons.insert(icon, state);
                    cx.notify();
                });
            })
            .detach();
        }
    }
}
