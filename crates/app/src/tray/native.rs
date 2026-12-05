//! Windows 与 macOS 托盘：tray-icon。托盘图标和菜单属于主线程，所以在 GPUI 主线程上创建和更新。

use std::sync::Arc;

use async_channel::Sender;
use tokio::runtime::Handle;
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::model::{MenuEntry, TrayIconKind};
use super::{TrayEvent, Update, icon};

/// macOS 菜单栏 18pt @2x（36×36 px）贴合 HIG 视觉重量；Windows 32×32 px
const ICON_SIZE: u32 = if cfg!(target_os = "macos") { 36 } else { 32 };
const ICON_SCALE: f64 = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };

pub(super) struct Backend {
    tray: TrayIcon,
    icon: TrayIconKind,
    menu_on_click: bool,
}

impl Backend {
    pub fn spawn(_rt: &Handle, events: Sender<TrayEvent>, update: Update, tooltip: String) -> anyhow::Result<Self> {
        let tx = events.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                let _ = tx.try_send(TrayEvent::Activate);
            }
        }));
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some((generation, index)) = parse_id(&event.id.0) {
                let _ = events.try_send(TrayEvent::Menu { generation, index });
            }
        })));

        let builder = TrayIconBuilder::new().with_id(cm_platform::APP_ID);
        let builder = with_tray_icon(builder, update.icon, tray_icon(update.icon)?);
        let tray = builder
            .with_tooltip(&tooltip)
            .with_menu(Box::new(build_menu(&update)?))
            .with_menu_on_left_click(update.menu_on_click)
            .build()?;
        Ok(Self { tray, icon: update.icon, menu_on_click: update.menu_on_click })
    }

    pub fn update(&mut self, update: Update) {
        if update.icon != self.icon {
            match tray_icon(update.icon) {
                Ok(icon) => {
                    if let Err(e) = set_tray_icon(&self.tray, update.icon, icon) {
                        tracing::warn!("failed to set the tray icon: {e}");
                    }
                }
                Err(e) => tracing::warn!("failed to render the tray icon: {e}"),
            }
            self.icon = update.icon;
        }
        if update.menu_on_click != self.menu_on_click {
            self.tray.set_show_menu_on_left_click(update.menu_on_click);
            self.menu_on_click = update.menu_on_click;
        }
        match build_menu(&update) {
            Ok(menu) => self.tray.set_menu(Some(Box::new(menu))),
            Err(e) => tracing::warn!("failed to build the tray menu: {e}"),
        }
    }

    pub fn set_tooltip(&mut self, tooltip: String) {
        if let Err(e) = self.tray.set_tooltip(Some(tooltip)) {
            tracing::warn!("failed to set the tray tooltip: {e}");
        }
    }

    pub fn shutdown(self) {
        drop(self.tray);
    }
}

fn tray_icon(kind: TrayIconKind) -> anyhow::Result<Icon> {
    Ok(Icon::from_rgba_with_scale(icon::rgba(kind, ICON_SIZE), ICON_SIZE, ICON_SIZE, ICON_SCALE)?)
}

#[cfg(target_os = "macos")]
fn with_tray_icon(builder: TrayIconBuilder, kind: TrayIconKind, icon: Icon) -> TrayIconBuilder {
    if icon::is_template(kind) { builder.with_icon_templated(icon) } else { builder.with_icon(icon) }
}

#[cfg(not(target_os = "macos"))]
fn with_tray_icon(builder: TrayIconBuilder, _kind: TrayIconKind, icon: Icon) -> TrayIconBuilder {
    builder.with_icon(icon)
}

#[cfg(target_os = "macos")]
fn set_tray_icon(tray: &TrayIcon, kind: TrayIconKind, icon: Icon) -> tray_icon::Result<()> {
    if icon::is_template(kind) { tray.set_icon_templated(Some(icon)) } else { tray.set_icon(Some(icon)) }
}

#[cfg(not(target_os = "macos"))]
fn set_tray_icon(tray: &TrayIcon, _kind: TrayIconKind, icon: Icon) -> tray_icon::Result<()> {
    tray.set_icon(Some(icon))
}

fn menu_id(generation: u64, index: usize) -> String {
    format!("g{generation}-{index}")
}

fn parse_id(id: &str) -> Option<(u64, usize)> {
    let (generation, index) = id.strip_prefix('g')?.split_once('-')?;
    Some((generation.parse().ok()?, index.parse().ok()?))
}

/// Windows 菜单把 `&` 当作助记符前缀，macOS 原样显示
fn escape_label(label: &str) -> String {
    if cfg!(windows) { label.replace('&', "&&") } else { label.to_owned() }
}

fn build_menu(update: &Update) -> anyhow::Result<Menu> {
    let menu = Menu::new();
    for item in build_items(&update.menu, update.generation)? {
        menu.append(item.as_ref())?;
    }
    Ok(menu)
}

fn build_items(entries: &[MenuEntry<usize>], generation: u64) -> anyhow::Result<Vec<Box<dyn IsMenuItem>>> {
    let mut out: Vec<Box<dyn IsMenuItem>> = Vec::new();
    for entry in entries {
        match entry {
            MenuEntry::Item { id, label, enabled, checked } => {
                // 没有 id 的标题行用一个不会被解析的 id
                let item_id = id.map(|index| menu_id(generation, index)).unwrap_or_else(|| "title".to_owned());
                let enabled = *enabled && id.is_some();
                match checked {
                    Some(checked) => out.push(Box::new(CheckMenuItem::with_id(
                        item_id,
                        escape_label(label),
                        enabled,
                        *checked,
                        None,
                    ))),
                    None => out.push(Box::new(MenuItem::with_id(item_id, escape_label(label), enabled, None))),
                }
            }
            // 没有原生的单选项，用勾选项代替
            MenuEntry::Radio { items, selected } => {
                for (i, (index, label)) in items.iter().enumerate() {
                    out.push(Box::new(CheckMenuItem::with_id(
                        menu_id(generation, *index),
                        escape_label(label),
                        true,
                        i == *selected,
                        None,
                    )));
                }
            }
            MenuEntry::Submenu { label, enabled, items } => {
                let submenu = Submenu::new(escape_label(label), *enabled);
                for item in build_items(items, generation)? {
                    submenu.append(item.as_ref())?;
                }
                out.push(Box::new(submenu));
            }
            MenuEntry::Separator => out.push(Box::new(PredefinedMenuItem::separator())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_ids() {
        assert_eq!(parse_id(&menu_id(12, 3)), Some((12, 3)));
        assert_eq!(parse_id("title"), None);
    }
}
