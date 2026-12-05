//! 托盘的接线：模型变化时重建菜单，点击转成命令（docs/07-platform.md §1）

use std::time::Duration;

use cm_config::settings::TrayClickAction;
use cm_core::proxies::{GLOBAL, ProxyView};
use cm_mihomo::TunnelMode;
use gpui_kit::App;

use super::{AppGlobal, notify};
use crate::command::Command;
use crate::models;
use crate::tray::model::{self, DirKind, MenuId, TrayInputs, TrayModel};
use crate::tray::{Tray, TrayEvent};

/// 状态连续变化（例如批量测速）时合并重建
const REBUILD_DELAY: Duration = Duration::from_millis(200);

pub fn init(cx: &mut App) {
    let (tx, rx) = async_channel::unbounded();
    let core = super::core(cx);
    match Tray::new(build_model(cx), build_tooltip(cx), core.rt(), tx) {
        Ok(tray) => {
            let global = cx.global_mut::<AppGlobal>();
            global.tray = Some(tray);
            global.tray_available = true;
        }
        Err(e) => tracing::warn!("cannot create the tray icon: {e:#}"),
    }

    let models = super::models(cx).clone();
    cx.observe(&models.settings, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.base, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.run, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.profiles, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.proxies, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.delays, |_, cx| schedule_rebuild(cx)).detach();
    cx.observe(&models.traffic, |_, cx| update_tooltip(cx)).detach();

    cx.spawn(async move |cx| {
        while let Ok(event) = rx.recv().await {
            cx.update(|cx| handle_event(event, cx));
        }
    })
    .detach();
}

fn build_model(cx: &App) -> TrayModel {
    let models = super::models(cx);
    model::build(&TrayInputs {
        settings: models.settings.read(cx).get(),
        base: models.base.read(cx).get(),
        run: models.run.read(cx).get(),
        profiles: models.profiles.read(cx).get(),
        proxies: models.proxies.read(cx).get(),
        delays: models.delays.read(cx).get(),
    })
}

/// 规则模式下取第一个组的当前节点，全局模式下取 GLOBAL 的
fn current_node(view: &ProxyView) -> Option<&str> {
    let group = match view.mode {
        TunnelMode::Global => view.group(GLOBAL),
        _ => view.visible_groups().next(),
    };
    group?.group.now.as_deref()
}

fn build_tooltip(cx: &App) -> String {
    let models = super::models(cx);
    let profiles = models.profiles.read(cx).get();
    let traffic = models.traffic.read(cx).get();
    let node =
        if models.run.read(cx).get().core.is_running() { current_node(models.proxies.read(cx).get()) } else { None };
    model::tooltip(profiles.current_item().map(|p| p.name.as_str()), node, traffic.up, traffic.down)
}

fn schedule_rebuild(cx: &mut App) {
    let global = cx.global::<AppGlobal>();
    if global.tray.is_none() || global.tray_rebuild.is_some() {
        return;
    }
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(REBUILD_DELAY).await;
        cx.update(|cx| {
            cx.global_mut::<AppGlobal>().tray_rebuild = None;
            rebuild(cx);
        });
    });
    cx.global_mut::<AppGlobal>().tray_rebuild = Some(task);
}

pub fn rebuild(cx: &mut App) {
    if cx.global::<AppGlobal>().tray.is_none() {
        return;
    }
    let model = build_model(cx);
    let tooltip = build_tooltip(cx);
    if let Some(tray) = cx.global_mut::<AppGlobal>().tray.as_mut() {
        tray.set_model(model);
        tray.set_tooltip(tooltip);
    }
}

fn update_tooltip(cx: &mut App) {
    if cx.global::<AppGlobal>().tray.is_none() {
        return;
    }
    let tooltip = build_tooltip(cx);
    if let Some(tray) = cx.global_mut::<AppGlobal>().tray.as_mut() {
        tray.set_tooltip(tooltip);
    }
}

fn handle_event(event: TrayEvent, cx: &mut App) {
    match event {
        TrayEvent::Activate => {
            let command = match models::settings(cx).tray.click_action {
                TrayClickAction::ToggleWindow => Command::ToggleWindow,
                TrayClickAction::ToggleSystemProxy => Command::ToggleSystemProxy,
                TrayClickAction::ToggleTun => Command::ToggleTun,
                // 菜单由托盘宿主弹出
                TrayClickAction::ShowMenu => return,
            };
            super::run(command, cx);
        }
        TrayEvent::Menu { generation, index } => {
            let id = cx.global_mut::<AppGlobal>().tray.as_mut().and_then(|tray| tray.resolve(generation, index));
            if let Some(id) = id {
                activate(id, cx);
            }
        }
        #[cfg(target_os = "linux")]
        TrayEvent::Available(available) => {
            tracing::debug!(available, "tray availability changed");
            cx.global_mut::<AppGlobal>().tray_available = available;
        }
    }
}

fn activate(id: MenuId, cx: &mut App) {
    match id {
        MenuId::Command(command) => super::run(command, cx),
        MenuId::SelectProxy { group, node } => super::select_proxy(group, node, cx),
        MenuId::UseProfile(uid) => super::use_profile(uid, cx),
        MenuId::OpenDir(kind) => {
            let core = super::core(cx);
            let paths = core.paths();
            let dir = match kind {
                DirKind::Data => paths.data_dir().to_path_buf(),
                DirKind::Logs => paths.logs_dir(),
                DirKind::Cores => paths.cores_dir(),
            };
            if let Err(e) = std::fs::create_dir_all(&dir) {
                notify::warning(format!("{}: {e}", dir.display()), cx);
                return;
            }
            cx.open_with_system(&dir);
        }
    }
}

/// 退出前移除托盘图标
pub fn shutdown(cx: &mut App) {
    if let Some(tray) = cx.global_mut::<AppGlobal>().tray.take() {
        tray.shutdown();
    }
}
