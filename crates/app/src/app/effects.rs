//! 界面负责的设置副作用（docs/04-config.md §5）：开机自启、语言、主题、托盘

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use cg_config::settings::Theme as ThemeSetting;
use cg_config::{AppSettings, Effects};
use cg_core::settings::EffectHandler;
use cg_core::{CoreError, ErrorKind};
use futures::future::BoxFuture;
use gpui_kit::App;
use gpui_kit::component::{Theme, ThemeConfig, ThemeMode, ThemeRegistry};
use tokio::sync::watch;

use super::tray_ctl;
use crate::{i18n, models, theme};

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
    watch_themes(cx);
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

/// 自定义主题的目录，文件变化后重新加载
fn watch_themes(cx: &mut App) {
    // GPUI Kit 重新加载后按名字换回未叠加强调色的主题，这里再按设置应用一次
    cx.observe_global::<ThemeRegistry>(apply_theme).detach();
    let dir = super::core(cx).paths().themes_dir();
    if let Err(e) = ThemeRegistry::watch_dir(dir, cx, apply_theme) {
        tracing::warn!("cannot watch the themes directory: {e}");
    }
}

/// 设置为跟随系统时，系统外观变化后也要调用
pub fn apply_theme(cx: &mut App) {
    let general = models::settings(cx).general.clone();
    let mode = match general.theme {
        ThemeSetting::Light => ThemeMode::Light,
        ThemeSetting::Dark => ThemeMode::Dark,
        ThemeSetting::System => cx.window_appearance().into(),
    };
    let overrides = theme::Overrides::of(&general);
    let installed = theme::installed_fonts(cx);
    let registry = ThemeRegistry::global(cx);
    let config = |name: Option<&str>, mode| {
        let base = theme::selected(registry, name, mode);
        let mut overrides = overrides.clone();
        if overrides.accent.is_none() && theme::is_default_theme(registry, &base, mode) {
            overrides.accent = Some(theme::default_accent());
        }
        Rc::new(theme::customize(&base, &overrides, installed))
    };
    let light = config(general.light_theme.as_deref(), ThemeMode::Light);
    let dark = config(general.dark_theme.as_deref(), ThemeMode::Dark);
    let current = Theme::global(cx);
    if current.mode == mode && same(&current.light_theme, &light) && same(&current.dark_theme, &dark) {
        return;
    }
    let current = Theme::global_mut(cx);
    current.light_theme = light;
    current.dark_theme = dark;
    Theme::change(mode, None, cx);
}

/// 叠加设置后每次都是新的 `Rc`，比较内容
fn same(a: &Rc<ThemeConfig>, b: &Rc<ThemeConfig>) -> bool {
    Rc::ptr_eq(a, b) || serde_json::to_value(&**a).ok() == serde_json::to_value(&**b).ok()
}
