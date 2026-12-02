//! 托盘内容（docs/07-platform.md §1.1–1.2）：由各快照纯函数地计算，平台后端只负责显示

use cg_config::settings::{Page, TrayClickAction, TrayProxyGroups};
use cg_config::{AppSettings, ClashBase, Profiles, Uid};
use cg_core::core::manager::{CoreState, RunState};
use cg_core::proxies::{DelayMap, GroupView, ProxyView, test_url};
use cg_mihomo::ProxyKind;
use rust_i18n::t;

use crate::command::Command;
use crate::fmt;

/// 组内超过这个数量时只列出前面的，末尾放“更多…”
const MAX_GROUP_ITEMS: usize = 100;
/// Windows 托盘 tooltip 的长度上限（UTF-16 单位，不含结尾的 0）
const TOOLTIP_LIMIT: usize = 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrayIconKind {
    Idle,
    SysProxy,
    Tun,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DirKind {
    Data,
    Logs,
    Cores,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MenuId {
    Command(Command),
    SelectProxy { group: String, node: String },
    UseProfile(Uid),
    OpenDir(DirKind),
}

/// `I` 是菜单项的标识。构建时为 [`MenuId`]，交给后端前换成序号（[`TrayModel::number`]）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MenuEntry<I = MenuId> {
    /// `id` 为 `None` 的是不可点击的标题行
    Item {
        id: Option<I>,
        label: String,
        enabled: bool,
        checked: Option<bool>,
    },
    Radio {
        items: Vec<(I, String)>,
        selected: usize,
    },
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<MenuEntry<I>>,
    },
    Separator,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayModel {
    pub icon: TrayIconKind,
    pub menu: Vec<MenuEntry>,
    /// 左键直接弹出菜单
    pub menu_on_click: bool,
}

pub struct TrayInputs<'a> {
    pub settings: &'a AppSettings,
    pub base: &'a ClashBase,
    pub run: &'a RunState,
    pub profiles: &'a Profiles,
    pub proxies: &'a ProxyView,
    pub delays: &'a DelayMap,
}

impl TrayModel {
    /// 把菜单项标识换成序号，返回序号 → [`MenuId`] 的表。
    /// 后端拿序号拼菜单 id，组名、节点名里的任意字符都不用转义。
    pub fn number(&self) -> (Vec<MenuEntry<usize>>, Vec<MenuId>) {
        let mut table = Vec::new();
        let entries = number_entries(&self.menu, &mut table);
        (entries, table)
    }
}

fn intern(table: &mut Vec<MenuId>, id: &MenuId) -> usize {
    table.push(id.clone());
    table.len() - 1
}

fn number_entries(entries: &[MenuEntry], table: &mut Vec<MenuId>) -> Vec<MenuEntry<usize>> {
    entries
        .iter()
        .map(|entry| match entry {
            MenuEntry::Item { id, label, enabled, checked } => MenuEntry::Item {
                id: id.as_ref().map(|id| intern(table, id)),
                label: label.clone(),
                enabled: *enabled,
                checked: *checked,
            },
            MenuEntry::Radio { items, selected } => MenuEntry::Radio {
                items: items.iter().map(|(id, label)| (intern(table, id), label.clone())).collect(),
                selected: *selected,
            },
            MenuEntry::Submenu { label, enabled, items } => {
                MenuEntry::Submenu { label: label.clone(), enabled: *enabled, items: number_entries(items, table) }
            }
            MenuEntry::Separator => MenuEntry::Separator,
        })
        .collect()
}

fn item(id: MenuId, label: impl Into<String>) -> MenuEntry {
    MenuEntry::Item { id: Some(id), label: label.into(), enabled: true, checked: None }
}

fn command(command: Command, label: impl Into<String>) -> MenuEntry {
    item(MenuId::Command(command), label)
}

pub fn mode_label(mode: &str) -> String {
    match mode {
        "global" => t!("mode.global").into_owned(),
        "direct" => t!("mode.direct").into_owned(),
        _ => t!("mode.rule").into_owned(),
    }
}

pub fn build(inputs: &TrayInputs<'_>) -> TrayModel {
    let TrayInputs { settings, base, run, profiles, proxies, delays } = *inputs;
    let mode = base.mode();
    let mut menu = Vec::new();

    let mut title = format!("{} · {}", cg_platform::APP_NAME, mode_label(mode));
    if let Some(current) = profiles.current_item() {
        title.push_str(" · ");
        title.push_str(&current.name);
    }
    menu.push(MenuEntry::Item { id: None, label: title, enabled: false, checked: None });
    menu.push(command(Command::ShowWindow, t!("tray.show_window")));
    menu.push(MenuEntry::Separator);

    let modes = [("rule", Command::ModeRule), ("global", Command::ModeGlobal), ("direct", Command::ModeDirect)];
    menu.push(MenuEntry::Radio {
        items: modes.iter().map(|(name, command)| (MenuId::Command(*command), mode_label(name))).collect(),
        selected: modes.iter().position(|(name, _)| *name == mode).unwrap_or(0),
    });
    menu.push(MenuEntry::Separator);

    // 内核没有运行时 ProxyView 是旧的，不列出
    if run.core.is_running() && settings.tray.proxy_groups != TrayProxyGroups::Hidden {
        let groups: Vec<_> = proxies.visible_groups().map(|group| group_menu(group, settings, delays)).collect();
        if !groups.is_empty() {
            if settings.tray.proxy_groups == TrayProxyGroups::Inline {
                menu.extend(groups);
            } else {
                menu.push(MenuEntry::Submenu { label: t!("tray.proxies").into_owned(), enabled: true, items: groups });
            }
        }
    }
    menu.push(profiles_menu(profiles));
    menu.push(MenuEntry::Separator);

    let ports = &settings.core.ports;
    menu.push(MenuEntry::Item {
        id: Some(MenuId::Command(Command::ToggleSystemProxy)),
        label: t!("tray.system_proxy").into_owned(),
        enabled: ports.mixed || ports.http,
        checked: Some(settings.system_proxy.enable),
    });
    let tun_label = if run.tun_capable { t!("tray.tun") } else { t!("tray.tun_needs_service") };
    menu.push(MenuEntry::Item {
        id: Some(MenuId::Command(Command::ToggleTun)),
        label: tun_label.into_owned(),
        // 已经打开时总能关掉
        enabled: run.tun_capable || settings.tun.enable,
        checked: Some(settings.tun.enable),
    });
    menu.push(MenuEntry::Separator);

    menu.push(MenuEntry::Submenu {
        label: t!("tray.more").into_owned(),
        enabled: true,
        items: vec![
            command(Command::CloseAllConnections, t!("command.close_all_connections")),
            command(Command::CopyProxyEnv, t!("command.copy_proxy_env")),
            command(Command::RestartCore, t!("command.restart_core")),
            MenuEntry::Separator,
            item(MenuId::OpenDir(DirKind::Data), t!("tray.open_data_dir")),
            item(MenuId::OpenDir(DirKind::Logs), t!("tray.open_logs_dir")),
            item(MenuId::OpenDir(DirKind::Cores), t!("tray.open_cores_dir")),
        ],
    });
    menu.push(MenuEntry::Separator);
    menu.push(command(Command::Quit, t!("tray.quit")));

    TrayModel {
        icon: icon_kind(settings, run),
        menu,
        menu_on_click: settings.tray.click_action == TrayClickAction::ShowMenu,
    }
}

fn icon_kind(settings: &AppSettings, run: &RunState) -> TrayIconKind {
    if matches!(run.core, CoreState::Failed { .. } | CoreState::Crashed { .. }) {
        TrayIconKind::Error
    } else if settings.tun.enable {
        TrayIconKind::Tun
    } else if settings.system_proxy.enable {
        TrayIconKind::SysProxy
    } else {
        TrayIconKind::Idle
    }
}

fn group_menu(group: &GroupView, settings: &AppSettings, delays: &DelayMap) -> MenuEntry {
    let proxy = &group.group;
    // 只有 Selector 可以点选；URLTest 等列出来只为看当前节点
    let selectable = proxy.kind == ProxyKind::Selector;
    let url = test_url(None, Some(proxy), &settings.latency);
    let mut items: Vec<_> = group
        .members
        .iter()
        .take(MAX_GROUP_ITEMS)
        .map(|member| {
            let name = member.name();
            let delay = member.proxy().and_then(|p| delays.get(p, &url)).and_then(|d| fmt::delay(&d));
            let label = match delay {
                Some(delay) => format!("{name}    {delay}"),
                None => name.to_owned(),
            };
            MenuEntry::Item {
                id: Some(MenuId::SelectProxy { group: group.name().to_owned(), node: name.to_owned() }),
                label,
                enabled: selectable,
                checked: Some(proxy.now.as_deref() == Some(name)),
            }
        })
        .collect();
    if group.members.len() > MAX_GROUP_ITEMS {
        items.push(command(Command::Go(Page::Proxies), t!("tray.more_items")));
    }
    let label = match &proxy.now {
        Some(now) => format!("{}    {now}", group.name()),
        None => group.name().to_owned(),
    };
    MenuEntry::Submenu { label, enabled: !items.is_empty(), items }
}

fn profiles_menu(profiles: &Profiles) -> MenuEntry {
    let mut items: Vec<_> = profiles
        .items
        .iter()
        .filter(|p| p.kind.is_profile())
        .map(|p| MenuEntry::Item {
            id: Some(MenuId::UseProfile(p.uid.clone())),
            label: p.name.clone(),
            enabled: true,
            checked: Some(profiles.current.as_ref() == Some(&p.uid)),
        })
        .collect();
    if !items.is_empty() {
        items.push(MenuEntry::Separator);
    }
    items.push(command(Command::UpdateCurrentProfile, t!("command.update_current_profile")));
    items.push(command(Command::UpdateAllProfiles, t!("command.update_all_profiles")));
    MenuEntry::Submenu { label: t!("tray.profiles").into_owned(), enabled: true, items }
}

/// 第一行是应用名和当前订阅，其后是当前节点和速率，截断到 Windows 的长度上限
pub fn tooltip(profile: Option<&str>, node: Option<&str>, up: u64, down: u64) -> String {
    let mut text = cg_platform::APP_NAME.to_owned();
    if let Some(profile) = profile {
        text.push_str(" · ");
        text.push_str(profile);
    }
    if let Some(node) = node {
        text.push('\n');
        text.push_str(node);
    }
    text.push_str(&format!("\n↑ {}  ↓ {}", fmt::speed(up), fmt::speed(down)));
    truncate_utf16(&text, TOOLTIP_LIMIT).to_owned()
}

fn truncate_utf16(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > limit {
            return &text[..i];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use cg_config::{ProfileItem, ProfileKind};
    use cg_core::core::manager::{RunMode, ServiceHealth};
    use cg_mihomo::{Endpoint, Proxy, TunnelMode};
    use serde_json::json;

    use super::*;

    fn run_state(core: CoreState, tun_capable: bool) -> RunState {
        RunState {
            core,
            service: ServiceHealth::NotInstalled,
            service_version: None,
            is_elevated: false,
            tun_capable,
            controller: Endpoint::Tcp { base: "http://127.0.0.1:9090".parse().unwrap(), secret: None },
            core_version: None,
            core_path: None,
            channel: Default::default(),
        }
    }

    fn running() -> CoreState {
        CoreState::Running {
            mode: RunMode::Sidecar,
            pid: None,
            version: "v1".into(),
            since: std::time::SystemTime::now(),
        }
    }

    fn view(mode: TunnelMode, members: usize) -> ProxyView {
        let nodes: Vec<String> = (0..members).map(|i| format!("node-{i}")).collect();
        let mut proxies = vec![
            json!({"name": "Pick", "type": "Selector", "now": "node-0", "all": nodes}),
            json!({"name": "Auto", "type": "URLTest", "now": "node-1", "all": ["node-0", "node-1"]}),
            json!({"name": "GLOBAL", "type": "Selector", "now": "Pick", "all": ["Pick", "Auto"]}),
        ];
        proxies.extend(nodes.iter().map(|name| json!({"name": name, "type": "Vmess"})));
        let proxies: HashMap<String, Proxy> = proxies
            .into_iter()
            .map(|v| {
                let p: Proxy = serde_json::from_value(v).unwrap();
                (p.name.clone(), p)
            })
            .collect();
        ProxyView::build(mode, proxies, HashMap::new())
    }

    fn profiles() -> Profiles {
        let a = ProfileItem::new(ProfileKind::Local, "Home");
        let b = ProfileItem::new(ProfileKind::Remote, "Work");
        let merge = ProfileItem::new(ProfileKind::Merge, "merge");
        Profiles { current: Some(b.uid.clone()), items: vec![a, b, merge], ..Default::default() }
    }

    fn find<'a>(menu: &'a [MenuEntry], pred: &dyn Fn(&MenuEntry) -> bool) -> Option<&'a MenuEntry> {
        menu.iter().find_map(|entry| {
            if pred(entry) {
                return Some(entry);
            }
            match entry {
                MenuEntry::Submenu { items, .. } => find(items, pred),
                _ => None,
            }
        })
    }

    fn item_with(menu: &[MenuEntry], target: &MenuId) -> Option<(bool, Option<bool>)> {
        find(menu, &|e| matches!(e, MenuEntry::Item { id: Some(id), .. } if id == target)).map(|e| match e {
            MenuEntry::Item { enabled, checked, .. } => (*enabled, *checked),
            _ => unreachable!(),
        })
    }

    #[test]
    fn lists_groups_and_profiles() {
        let settings = AppSettings::default();
        let profiles = profiles();
        let run = run_state(running(), false);
        let proxies = view(TunnelMode::Rule, 3);
        let delays = DelayMap::default();
        let inputs = TrayInputs {
            settings: &settings,
            base: &ClashBase::default(),
            run: &run,
            profiles: &profiles,
            proxies: &proxies,
            delays: &delays,
        };
        let model = build(&inputs);

        let pick = |node: &str| MenuId::SelectProxy { group: "Pick".into(), node: node.into() };
        assert_eq!(item_with(&model.menu, &pick("node-0")), Some((true, Some(true))));
        assert_eq!(item_with(&model.menu, &pick("node-1")), Some((true, Some(false))));
        // URLTest 组只能看
        let auto = MenuId::SelectProxy { group: "Auto".into(), node: "node-1".into() };
        assert_eq!(item_with(&model.menu, &auto), Some((false, Some(true))));
        // 规则模式下没有 GLOBAL
        let global = MenuId::SelectProxy { group: "GLOBAL".into(), node: "Pick".into() };
        assert_eq!(item_with(&model.menu, &global), None);

        // 增强项不是订阅
        let uids: Vec<_> = profiles.items.iter().map(|p| p.uid.clone()).collect();
        assert_eq!(item_with(&model.menu, &MenuId::UseProfile(uids[0].clone())), Some((true, Some(false))));
        assert_eq!(item_with(&model.menu, &MenuId::UseProfile(uids[1].clone())), Some((true, Some(true))));
        assert_eq!(item_with(&model.menu, &MenuId::UseProfile(uids[2].clone())), None);

        // 没有服务也没有提权时 TUN 不能打开
        let tun = MenuId::Command(Command::ToggleTun);
        assert_eq!(item_with(&model.menu, &tun), Some((false, Some(false))));
        assert_eq!(model.icon, TrayIconKind::Idle);
    }

    #[test]
    fn hides_groups_when_stopped_or_hidden() {
        let mut settings = AppSettings::default();
        let profiles = Profiles::default();
        let proxies = view(TunnelMode::Rule, 3);
        let delays = DelayMap::default();
        let base = ClashBase::default();
        let pick = MenuId::SelectProxy { group: "Pick".into(), node: "node-0".into() };

        let failed = CoreState::Failed { error: cg_core::CoreError::internal("x"), last_output: Vec::new() };
        let run = run_state(failed, true);
        let model = build(&TrayInputs {
            settings: &settings,
            base: &base,
            run: &run,
            profiles: &profiles,
            proxies: &proxies,
            delays: &delays,
        });
        assert_eq!(item_with(&model.menu, &pick), None);
        assert_eq!(model.icon, TrayIconKind::Error);

        settings.tray.proxy_groups = TrayProxyGroups::Hidden;
        let run = run_state(running(), true);
        let model = build(&TrayInputs {
            settings: &settings,
            base: &base,
            run: &run,
            profiles: &profiles,
            proxies: &proxies,
            delays: &delays,
        });
        assert_eq!(item_with(&model.menu, &pick), None);
    }

    #[test]
    fn caps_long_groups() {
        let settings = AppSettings::default();
        let profiles = Profiles::default();
        let run = run_state(running(), true);
        let proxies = view(TunnelMode::Rule, MAX_GROUP_ITEMS + 5);
        let delays = DelayMap::default();
        let model = build(&TrayInputs {
            settings: &settings,
            base: &ClashBase::default(),
            run: &run,
            profiles: &profiles,
            proxies: &proxies,
            delays: &delays,
        });
        let last = MenuId::SelectProxy { group: "Pick".into(), node: format!("node-{}", MAX_GROUP_ITEMS) };
        assert_eq!(item_with(&model.menu, &last), None);
        let more = MenuId::Command(Command::Go(Page::Proxies));
        assert_eq!(item_with(&model.menu, &more), Some((true, None)));
    }

    #[test]
    fn numbers_every_id() {
        let model = TrayModel {
            icon: TrayIconKind::Idle,
            menu_on_click: false,
            menu: vec![
                MenuEntry::Item { id: None, label: "title".into(), enabled: false, checked: None },
                command(Command::ShowWindow, "show"),
                MenuEntry::Radio {
                    items: vec![
                        (MenuId::Command(Command::ModeRule), "r".into()),
                        (MenuId::Command(Command::ModeGlobal), "g".into()),
                    ],
                    selected: 1,
                },
                MenuEntry::Submenu { label: "more".into(), enabled: true, items: vec![command(Command::Quit, "quit")] },
            ],
        };
        let (entries, table) = model.number();
        assert_eq!(
            table,
            [Command::ShowWindow, Command::ModeRule, Command::ModeGlobal, Command::Quit].map(MenuId::Command)
        );
        assert!(matches!(entries[0], MenuEntry::Item { id: None, .. }));
        assert!(
            matches!(&entries[3], MenuEntry::Submenu { items, .. } if items[0] == MenuEntry::Item { id: Some(3), label: "quit".into(), enabled: true, checked: None })
        );
    }

    #[test]
    fn truncates_tooltips() {
        assert_eq!(truncate_utf16("abc", 2), "ab");
        // 代理平面外的字符占两个单位，不能拆开
        assert_eq!(truncate_utf16("a😀b", 2), "a");
        assert_eq!(truncate_utf16("a😀b", 3), "a😀");
        let long = "节点".repeat(100);
        let text = tooltip(Some("p"), Some(&long), 0, 0);
        assert!(text.encode_utf16().count() <= TOOLTIP_LIMIT);
    }
}
