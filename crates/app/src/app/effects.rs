//! 界面负责的设置副作用（docs/04-config.md §5）：开机自启、语言、主题、托盘

use std::path::PathBuf;
use std::sync::Arc;

use cg_config::settings::Theme as ThemeSetting;
use cg_config::{AppSettings, Effects};
use cg_core::settings::EffectHandler;
use cg_core::{CoreError, ErrorKind};
use futures::future::BoxFuture;
use gpui_kit::App;
use gpui_kit::component::{Theme, ThemeMode};
use tokio::sync::watch;

use super::tray_ctl;
use crate::{i18n, models};

struct UiEffects {
    settings: watch::Receiver<Arc<AppSettings>>,
    launcher: PathBuf,
    /// 语言、主题、托盘交给 GPUI 线程
    ui: async_channel::Sender<Effects>,
}

impl EffectHandler for UiEffects {
    fn run(&self, effect: Effects) -> BoxFuture<'_, cg_core::Result<()>> {
        Box::pin(async move {
            if effect == Effects::AUTOSTART {
                let enabled = self.settings.borrow().general.autostart;
                return sync_autostart(enabled, self.launcher.clone()).await;
            }
            let _ = self.ui.send(effect).await;
            Ok(())
        })
    }
}

async fn sync_autostart(enabled: bool, launcher: PathBuf) -> cg_core::Result<()> {
    let result = tokio::task::spawn_blocking(move || cg_platform::autostart::sync(enabled, &launcher))
        .await
        .map_err(|e| CoreError::internal(e.to_string()))?;
    match result {
        Ok(status) => {
            tracing::debug!(?status, "autostart synced");
            Ok(())
        }
        Err(e) => Err(CoreError::with_source(ErrorKind::Io, format!("cannot change the autostart entry: {e}"), e)),
    }
}

pub fn init(cx: &mut App) {
    let core = super::core(cx);
    let launcher = cx.global::<super::AppGlobal>().install.launcher.clone();
    let (tx, rx) = async_channel::unbounded();
    let handler = UiEffects { settings: core.settings(), launcher: launcher.clone(), ui: tx };
    core.register_effects(Effects::AUTOSTART | Effects::LANGUAGE | Effects::THEME | Effects::TRAY, Arc::new(handler));

    // 启动时按当前设置执行一次
    i18n::apply(models::settings(cx).general.language.as_deref());
    apply_theme(cx);
    let enabled = models::settings(cx).general.autostart;
    core.rt().spawn(async move {
        if let Err(e) = sync_autostart(enabled, launcher).await {
            tracing::warn!("{e}");
        }
    });

    cx.spawn(async move |cx| {
        while let Ok(effect) = rx.recv().await {
            cx.update(|cx| apply(effect, cx));
        }
    })
    .detach();
}

fn apply(effect: Effects, cx: &mut App) {
    if effect.contains(Effects::LANGUAGE) {
        i18n::apply(models::settings(cx).general.language.as_deref());
        tray_ctl::rebuild(cx);
        cx.refresh_windows();
    }
    if effect.contains(Effects::THEME) {
        apply_theme(cx);
    }
    if effect.contains(Effects::TRAY) {
        tray_ctl::rebuild(cx);
    }
}

/// 设置为跟随系统时，系统外观变化后也要调用
pub fn apply_theme(cx: &mut App) {
    let mode = match models::settings(cx).general.theme {
        ThemeSetting::Light => ThemeMode::Light,
        ThemeSetting::Dark => ThemeMode::Dark,
        ThemeSetting::System => cx.window_appearance().into(),
    };
    if Theme::global(cx).mode != mode {
        Theme::change(mode, None, cx);
        cx.refresh_windows();
    }
}
