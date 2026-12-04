//! 系统托盘（docs/07-platform.md §1）。菜单内容由 [`model::build`] 计算，这里只负责交给平台后端、
//! 把点击翻译回 [`MenuId`]。

mod icon;
pub mod model;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(windows, target_os = "macos"))]
mod native;

use async_channel::Sender;
#[cfg(target_os = "linux")]
use linux::Backend;
#[cfg(any(windows, target_os = "macos"))]
use native::Backend;
use tokio::runtime::Handle;

use self::model::{MenuEntry, MenuId, TrayIconKind, TrayModel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// 左键单击（菜单不在左键弹出时）
    Activate,
    Menu {
        generation: u64,
        index: usize,
    },
    /// 托盘宿主（Linux 上的 StatusNotifierWatcher）出现或消失。Windows 上图标创建后总是可见
    #[cfg(target_os = "linux")]
    Available(bool),
}

/// 交给后端的一次完整更新
#[derive(Clone, Debug)]
struct Update {
    generation: u64,
    icon: TrayIconKind,
    menu: Vec<MenuEntry<usize>>,
    menu_on_click: bool,
}

pub struct Tray {
    backend: Backend,
    model: TrayModel,
    tooltip: String,
    generation: u64,
    table: Vec<MenuId>,
    /// 上一版菜单的表：Windows 上已经弹出的菜单不会随 `set_menu` 更新，点击时仍带着旧的编号
    previous: Vec<MenuId>,
}

impl Tray {
    /// 必须在 GPUI 主线程调用（Windows 的托盘窗口属于创建它的线程）
    pub fn new(model: TrayModel, tooltip: String, rt: &Handle, events: Sender<TrayEvent>) -> anyhow::Result<Self> {
        let (menu, table) = model.number();
        let update = Update { generation: 0, icon: model.icon, menu, menu_on_click: model.menu_on_click };
        let backend = Backend::spawn(rt, events, update, tooltip.clone())?;
        Ok(Self { backend, model, tooltip, generation: 0, table, previous: Vec::new() })
    }

    pub fn set_model(&mut self, model: TrayModel) {
        if model != self.model {
            self.model = model;
            self.push();
        }
    }

    fn push(&mut self) {
        let (menu, table) = self.model.number();
        self.generation += 1;
        self.previous = std::mem::replace(&mut self.table, table);
        self.backend.update(Update {
            generation: self.generation,
            icon: self.model.icon,
            menu,
            menu_on_click: self.model.menu_on_click,
        });
    }

    pub fn set_tooltip(&mut self, tooltip: String) {
        if tooltip != self.tooltip {
            self.backend.set_tooltip(tooltip.clone());
            self.tooltip = tooltip;
        }
    }

    /// 点击对应的条目；更早的菜单上的点击返回 `None`
    pub fn resolve(&mut self, generation: u64, index: usize) -> Option<MenuId> {
        let table = if generation == self.generation {
            &self.table
        } else if generation + 1 == self.generation {
            &self.previous
        } else {
            return None;
        };
        let id = table.get(index).cloned();
        // Windows 的勾选项点击后自己翻转了勾选状态；命令可能不改变模型，按模型重画一遍
        if cfg!(windows) {
            self.push();
        }
        id
    }

    pub fn shutdown(self) {
        self.backend.shutdown();
    }
}
