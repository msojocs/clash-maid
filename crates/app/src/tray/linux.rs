//! Linux 托盘：StatusNotifierItem（ksni），在 tokio 上运行。
//!
//! `MENU_ON_ACTIVATE` 是编译期常量，切换“左键弹出菜单”时要换一个托盘类型重新注册。

use async_channel::Sender;
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, OfflineReason, ToolTip, TrayMethods as _};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::model::MenuEntry;
use super::{TrayEvent, Update, icon};

enum Msg {
    Update(Update),
    Tooltip(String),
    Shutdown,
}

pub(super) struct Backend {
    tx: mpsc::UnboundedSender<Msg>,
}

impl Backend {
    pub fn spawn(rt: &Handle, events: Sender<TrayEvent>, update: Update, tooltip: String) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        rt.spawn(run(rx, State { update, tooltip, events }));
        Ok(Self { tx })
    }

    pub fn update(&self, update: Update) {
        let _ = self.tx.send(Msg::Update(update));
    }

    pub fn set_tooltip(&self, tooltip: String) {
        let _ = self.tx.send(Msg::Tooltip(tooltip));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(Msg::Shutdown);
    }
}

#[derive(Clone)]
struct State {
    update: Update,
    tooltip: String,
    events: Sender<TrayEvent>,
}

struct KsniTray<const MENU_ON_ACTIVATE: bool>(State);

enum TrayHandle {
    Toggle(ksni::Handle<KsniTray<false>>),
    Menu(ksni::Handle<KsniTray<true>>),
}

impl TrayHandle {
    async fn spawn(state: State) -> Result<Self, ksni::Error> {
        // 没有托盘宿主时也注册，宿主出现后自动显示；宿主的上下线经 `Available` 报告
        if state.update.menu_on_click {
            KsniTray::<true>(state).assume_sni_available(true).spawn().await.map(Self::Menu)
        } else {
            KsniTray::<false>(state).assume_sni_available(true).spawn().await.map(Self::Toggle)
        }
    }

    async fn update(&self, f: impl FnOnce(&mut State) + Send) {
        match self {
            Self::Toggle(h) => h.update(|t| f(&mut t.0)).await,
            Self::Menu(h) => h.update(|t| f(&mut t.0)).await,
        };
    }

    async fn shutdown(&self) {
        match self {
            Self::Toggle(h) => h.shutdown().await,
            Self::Menu(h) => h.shutdown().await,
        }
    }
}

async fn spawn_tray(state: &State) -> Option<TrayHandle> {
    match TrayHandle::spawn(state.clone()).await {
        Ok(handle) => Some(handle),
        Err(e) => {
            tracing::warn!("failed to register the tray icon: {e}");
            let _ = state.events.try_send(TrayEvent::Available(false));
            None
        }
    }
}

async fn run(mut rx: mpsc::UnboundedReceiver<Msg>, mut state: State) {
    let mut handle = spawn_tray(&state).await;
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Update(update) => {
                let respawn = update.menu_on_click != state.update.menu_on_click;
                state.update = update;
                if respawn {
                    if let Some(old) = handle.take() {
                        old.shutdown().await;
                    }
                    handle = spawn_tray(&state).await;
                } else if let Some(handle) = &handle {
                    let update = state.update.clone();
                    handle.update(move |s| s.update = update).await;
                }
            }
            Msg::Tooltip(tooltip) => {
                state.tooltip = tooltip.clone();
                if let Some(handle) = &handle {
                    handle.update(move |s| s.tooltip = tooltip).await;
                }
            }
            Msg::Shutdown => break,
        }
    }
    if let Some(handle) = handle {
        handle.shutdown().await;
    }
}

impl<const MENU_ON_ACTIVATE: bool> ksni::Tray for KsniTray<MENU_ON_ACTIVATE> {
    const MENU_ON_ACTIVATE: bool = MENU_ON_ACTIVATE;

    fn id(&self) -> String {
        cg_platform::APP_ID.to_owned()
    }

    fn title(&self) -> String {
        cg_platform::APP_NAME.to_owned()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon::argb_pixmaps(self.0.update.icon)
    }

    fn tool_tip(&self) -> ToolTip {
        let (title, description) = self.0.tooltip.split_once('\n').unwrap_or((&self.0.tooltip, ""));
        ToolTip { title: title.to_owned(), description: escape_markup(description), ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.0.events.try_send(TrayEvent::Activate);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        convert(&self.0.update.menu, self.0.update.generation)
    }

    fn watcher_online(&self) {
        let _ = self.0.events.try_send(TrayEvent::Available(true));
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::info!("tray host went offline: {reason:?}");
        let _ = self.0.events.try_send(TrayEvent::Available(false));
        // 保持注册，宿主回来后继续显示
        true
    }
}

fn convert<const M: bool>(entries: &[MenuEntry<usize>], generation: u64) -> Vec<MenuItem<KsniTray<M>>> {
    let activate = move |index: usize| -> Box<dyn Fn(&mut KsniTray<M>) + Send> {
        Box::new(move |t: &mut KsniTray<M>| {
            let _ = t.0.events.try_send(TrayEvent::Menu { generation, index });
        })
    };
    entries
        .iter()
        .map(|entry| match entry {
            MenuEntry::Item { id, label, enabled, checked: None } => StandardItem {
                label: escape_label(label),
                enabled: *enabled && id.is_some(),
                activate: id.map(activate).unwrap_or_else(|| Box::new(|_| {})),
                ..Default::default()
            }
            .into(),
            MenuEntry::Item { id, label, enabled, checked: Some(checked) } => CheckmarkItem {
                label: escape_label(label),
                enabled: *enabled && id.is_some(),
                checked: *checked,
                activate: id.map(activate).unwrap_or_else(|| Box::new(|_| {})),
                ..Default::default()
            }
            .into(),
            MenuEntry::Radio { items, selected } => {
                let ids: Vec<usize> = items.iter().map(|(id, _)| *id).collect();
                RadioGroup {
                    selected: *selected,
                    select: Box::new(move |t: &mut KsniTray<M>, i| {
                        if let Some(&index) = ids.get(i) {
                            let _ = t.0.events.try_send(TrayEvent::Menu { generation, index });
                        }
                    }),
                    options: items
                        .iter()
                        .map(|(_, label)| RadioItem { label: escape_label(label), ..Default::default() })
                        .collect(),
                }
                .into()
            }
            MenuEntry::Submenu { label, enabled, items } => SubMenu {
                label: escape_label(label),
                enabled: *enabled,
                submenu: convert(items, generation),
                ..Default::default()
            }
            .into(),
            MenuEntry::Separator => MenuItem::Separator,
        })
        .collect()
}

/// dbusmenu 把 `_` 当作助记符前缀
fn escape_label(label: &str) -> String {
    label.replace('_', "__")
}

/// tooltip 的描述可以含少量 HTML 标记
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
