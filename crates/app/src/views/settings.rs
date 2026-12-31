//! 设置页（docs/06-ui.md §4.8）。
//!
//! 设置组件按位置保存输入框的状态，所以每组的条目固定不变，不可用的条目用 `disabled` 表示。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use cm_config::base::LINUX_ONLY_PORTS;
use cm_config::settings::{
    CloseBehavior, CoreChannel, CoreSettings, DEFAULT_PAC, EnvType, ExternalController, GeneralSettings, LogLevel,
    Page, PortSwitches, Theme, TrayClickAction, TrayProxyGroups, UpdateChannel, generate_secret, parse_listen,
};
use cm_config::{AppSettings, ClashBase, DnsConfig, yaml};
use cm_core::core::manager::{CoreState, ServiceHealth};
use cm_core::core::service_admin::ServiceAction;
use cm_core::core::upgrade::{CoreUpdate, UpgradeProgress};
use cm_core::geo::GeoProgress;
use cm_core::runtime::service::random_port;
use cm_core::settings::Timing;
use cm_core::sysproxy::PORT_PLACEHOLDER;
use cm_core::updater::{self, AppUpdate, AppUpdateProgress};
use cm_core::{CoreError, CoreTask, ErrorKind};
use cm_platform::sysproxy::split_bypass;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::animation::ease_out_cubic;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::color_picker::{ColorPickerEvent, ColorPickerState, ColorSelect};
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::setting::{
    NumberFieldOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, ThemeMode, ThemeRegistry, WindowExt as _, h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, Hsla, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Task, Window, div, px,
};
use rust_i18n::t;
use serde_yaml_ng::Value;

use super::common::spinner;
use super::dns_dialog;
use super::text_dialog::{Preset, TextDialog};
use crate::app::hotkeys::{self, Hotkeys, Unavailable};
use crate::app::{self, notify, service};
use crate::command::Command;
use crate::{fmt, i18n, models, theme};

type FontSelect = SelectState<SearchableVec<SharedString>>;

const THEMES: &[(Theme, &str)] = &[
    (Theme::System, "settings.general.theme_system"),
    (Theme::Light, "settings.general.theme_light"),
    (Theme::Dark, "settings.general.theme_dark"),
];

/// 终端的名字不翻译
const ENV_TYPES: &[(EnvType, &str)] = &[
    (EnvType::Bash, "Bash / Zsh"),
    (EnvType::Fish, "Fish"),
    (EnvType::Nushell, "Nushell"),
    (EnvType::Powershell, "PowerShell"),
    (EnvType::Cmd, "CMD"),
];

const CLOSE_BEHAVIORS: &[(CloseBehavior, &str)] =
    &[(CloseBehavior::ToTray, "settings.general.close_to_tray"), (CloseBehavior::Quit, "settings.general.close_quit")];

const CLICK_ACTIONS: &[(TrayClickAction, &str)] = &[
    (TrayClickAction::ToggleWindow, "settings.tray.click_toggle_window"),
    (TrayClickAction::ToggleSystemProxy, "settings.tray.click_toggle_sysproxy"),
    (TrayClickAction::ToggleTun, "settings.tray.click_toggle_tun"),
    (TrayClickAction::ShowMenu, "settings.tray.click_show_menu"),
];

const TRAY_GROUPS: &[(TrayProxyGroups, &str)] = &[
    (TrayProxyGroups::Submenu, "settings.tray.groups_submenu"),
    (TrayProxyGroups::Inline, "settings.tray.groups_inline"),
    (TrayProxyGroups::Hidden, "settings.tray.groups_hidden"),
];

const APP_LOG_LEVELS: [LogLevel; 5] =
    [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace];

/// mihomo 的 `log-level`
const CORE_LOG_LEVELS: [&str; 5] = ["silent", "error", "warning", "info", "debug"];

const CORE_CHANNELS: &[(CoreChannel, &str)] =
    &[(CoreChannel::Stable, "settings.core.channel_stable"), (CoreChannel::Alpha, "settings.core.channel_alpha")];

const UPDATE_CHANNELS: &[(UpdateChannel, &str)] = &[
    (UpdateChannel::Stable, "settings.general.update_stable"),
    (UpdateChannel::Alpha, "settings.general.update_alpha"),
];

/// 入站端口：端口号在 clash-base.yaml 中，开关在应用设置中
struct InboundPort {
    key: &'static str,
    title: &'static str,
    desc: &'static str,
    enabled: fn(&PortSwitches) -> bool,
    set_enabled: fn(&mut PortSwitches, bool),
}

static PORTS: [InboundPort; 5] = [
    InboundPort {
        key: "mixed-port",
        title: "settings.network.mixed_port",
        desc: "settings.network.mixed_port_desc",
        enabled: |p| p.mixed,
        set_enabled: |p, v| p.mixed = v,
    },
    InboundPort {
        key: "port",
        title: "settings.network.http_port",
        desc: "settings.network.http_port_desc",
        enabled: |p| p.http,
        set_enabled: |p, v| p.http = v,
    },
    InboundPort {
        key: "socks-port",
        title: "settings.network.socks_port",
        desc: "settings.network.socks_port_desc",
        enabled: |p| p.socks,
        set_enabled: |p, v| p.socks = v,
    },
    InboundPort {
        key: "redir-port",
        title: "settings.network.redir_port",
        desc: "settings.network.redir_port_desc",
        enabled: |p| p.redir,
        set_enabled: |p, v| p.redir = v,
    },
    InboundPort {
        key: "tproxy-port",
        title: "settings.network.tproxy_port",
        desc: "settings.network.tproxy_port_desc",
        enabled: |p| p.tproxy,
        set_enabled: |p, v| p.tproxy = v,
    },
];

/// 网卡地址的缓存时间
const LAN_REFRESH: Duration = Duration::from_secs(5);

/// 快捷键页在 `render` 里的位置，离开这一页时结束录入
const HOTKEYS_PAGE: usize = 8;

/// 设置页位置跳转动画时长与帧间隔
const JUMP_SCROLL_DURATION: Duration = Duration::from_millis(220);
const JUMP_HIGHLIGHT_DURATION: Duration = Duration::from_millis(550);
const JUMP_FRAME: Duration = Duration::from_millis(16);

#[derive(Clone, Copy)]
struct JumpAnim {
    target: SelectIndex,
    page_changed: bool,
    /// 滚动滑入起始垂直偏移（正值表示向下跳转、内容从下方上滑；负值表示向上跳转、内容从上方下滑）
    slide_px: f32,
    started: Instant,
}

impl JumpAnim {
    fn duration(&self) -> Duration {
        if self.target.group_ix.is_some() { JUMP_HIGHLIGHT_DURATION } else { JUMP_SCROLL_DURATION }
    }

    fn finished(&self) -> bool {
        self.started.elapsed() >= self.duration()
    }

    fn apply_group(&self, page_ix: usize, group_ix: usize, mut group: SettingGroup, cx: &App) -> SettingGroup {
        if self.target.page_ix != page_ix {
            return group;
        }
        let elapsed = self.started.elapsed().as_secs_f32();
        if self.slide_px.abs() > f32::EPSILON {
            let t = ease_out_cubic((elapsed / JUMP_SCROLL_DURATION.as_secs_f32()).clamp(0.0, 1.0));
            group = group.relative().top(px(self.slide_px * (1.0 - t)));
            if self.page_changed {
                group = group.opacity(0.45 + 0.55 * t);
            }
        }
        if self.target.group_ix == Some(group_ix) {
            let t = ease_out_cubic((elapsed / JUMP_HIGHLIGHT_DURATION.as_secs_f32()).clamp(0.0, 1.0));
            let fade = 1.0 - t;
            let theme = cx.theme();
            group = group
                .rounded(theme.radius_lg)
                .bg(theme.primary.opacity(0.09 * fade))
                .border_color(theme.primary.opacity(0.65 * fade));
        }
        group
    }
}

#[derive(Clone, Copy)]
struct PageAnim {
    anim: Option<JumpAnim>,
    page_ix: usize,
}

impl PageAnim {
    fn style(self, group_ix: usize, group: SettingGroup, cx: &App) -> SettingGroup {
        match self.anim {
            Some(anim) => anim.apply_group(self.page_ix, group_ix, group, cx),
            None => group,
        }
    }

    fn group(self, page: SettingPage, group_ix: usize, group: SettingGroup, cx: &App) -> SettingPage {
        page.group(self.style(group_ix, group, cx))
    }

    fn groups(self, page: SettingPage, groups: impl IntoIterator<Item = SettingGroup>, cx: &App) -> SettingPage {
        page.groups(groups.into_iter().enumerate().map(|(ix, g)| self.style(ix, g, cx)))
    }
}

pub struct SettingsPage {
    /// 本机的局域网地址和读取的时间，允许局域网连接时才读取
    lan: Option<(Instant, Vec<Ipv4Addr>)>,
    /// AppImage 和 tar 包是否已集成到桌面；其他安装方式为 `None`
    desktop: Option<bool>,
    /// 正在集成到桌面或者移除
    desktop_task: Option<Task<()>>,
    /// 设置组件的状态，用来知道显示的是哪一页
    state: Entity<SettingsState>,
    /// 最近一次选中的设置页与分组，用于检测点击跳转并播放过渡动画
    last_index: SelectIndex,
    jump_anim: Option<JumpAnim>,
    jump_task: Option<Task<()>>,
    /// 强调色的取色器
    accent: Entity<ColorPickerState>,
    /// 界面字体、等宽字体的选择框
    ui_font: Entity<FontSelect>,
    mono_font: Entity<FontSelect>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let state = cx.new(|cx| SettingsState::new(window, cx));
        let general = models::settings(cx).general.clone();
        let accent_color = theme::parse_accent(general.accent_color.as_deref());
        let accent = cx.new(|cx| {
            let state = ColorPickerState::new(window, cx);
            match accent_color {
                Some(color) => state.default_value(color),
                None => state,
            }
        });
        let fonts: Vec<_> = theme::installed_fonts(cx).iter().map(|name| SharedString::from(name.clone())).collect();
        let ui_font = font_select(&fonts, general.font_family.as_deref(), window, cx);
        let mono_font = font_select(&fonts, general.mono_font_family.as_deref(), window, cx);
        let subscriptions = vec![
            cx.observe(&models.settings, |_, _, cx| cx.notify()),
            cx.observe_in(&models.settings, window, |this, _, window, cx| this.sync_pickers(window, cx)),
            cx.subscribe(&accent, |_, _, event: &ColorPickerEvent, cx| {
                let ColorPickerEvent::Change(color) = event;
                let text = color.map(theme::accent_text);
                // 拖动滑块时连续变化
                models::update_settings(cx, Timing::Debounced, move |s| s.general.accent_color = text.clone());
            }),
            cx.subscribe(&ui_font, |_, _, event, cx| set_font(event, |s| &mut s.general.font_family, cx)),
            cx.subscribe(&mono_font, |_, _, event, cx| set_font(event, |s| &mut s.general.mono_font_family, cx)),
            // 主题目录里的文件变了
            cx.observe_global::<ThemeRegistry>(|_, cx| cx.notify()),
            cx.observe(&models.base, |_, _, cx| cx.notify()),
            cx.observe(&models.dns, |_, _, cx| cx.notify()),
            cx.observe(&models.runtime, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.sysproxy, |_, _, cx| cx.notify()),
            cx.observe(&models.upgrade, |_, _, cx| cx.notify()),
            cx.observe(&models.app_update, |_, _, cx| cx.notify()),
            cx.observe(&models.geo, |_, _, cx| cx.notify()),
            cx.observe(&models.service, |_, _, cx| cx.notify()),
            cx.observe_global::<Hotkeys>(|_, cx| cx.notify()),
            // 录入按键时离开快捷键页或者切到其他程序，就结束录入；同时检测目录跳转触发过渡动画
            cx.observe(&state, |this, state, cx| {
                let current = state.read(cx).selected_index();
                if current.page_ix != HOTKEYS_PAGE {
                    hotkeys::stop_recording(cx);
                }
                if current != this.last_index {
                    let prev = this.last_index;
                    let page_changed = current.page_ix != prev.page_ix;
                    let slide_px = if page_changed {
                        if current.page_ix > prev.page_ix { 18.0 } else { -18.0 }
                    } else {
                        match current.group_ix.unwrap_or(0).cmp(&prev.group_ix.unwrap_or(0)) {
                            std::cmp::Ordering::Greater => 32.0,
                            std::cmp::Ordering::Less => -32.0,
                            std::cmp::Ordering::Equal => 0.0,
                        }
                    };
                    this.last_index = current;
                    this.start_jump_anim(current, page_changed, slide_px, cx);
                }
            }),
            cx.observe_window_activation(window, |_, window, cx| {
                if !window.is_window_active() {
                    hotkeys::stop_recording(cx);
                }
            }),
        ];
        cx.on_release(|_, cx| hotkeys::stop_recording(cx)).detach();
        let last_index = state.read(cx).selected_index();
        Self {
            lan: None,
            desktop: desktop_integrated(cx),
            desktop_task: None,
            state,
            last_index,
            jump_anim: None,
            jump_task: None,
            accent,
            ui_font,
            mono_font,
            _subscriptions: subscriptions,
        }
    }

    fn start_jump_anim(&mut self, target: SelectIndex, page_changed: bool, slide_px: f32, cx: &mut Context<Self>) {
        self.jump_anim = Some(JumpAnim { target, page_changed, slide_px, started: Instant::now() });
        cx.notify();
        if self.jump_task.is_some() {
            return;
        }
        self.jump_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(JUMP_FRAME).await;
                let keep_going = this.update(cx, |this, cx| {
                    if this.jump_anim.is_some_and(|a| a.finished()) {
                        this.jump_anim = None;
                    }
                    cx.notify();
                    let more = this.jump_anim.is_some();
                    if !more {
                        this.jump_task = None;
                    }
                    more
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// 设置在别处改了（恢复主题的颜色、重置设置、导入）时更新取色器和字体选择框
    fn sync_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let general = models::settings(cx).general.clone();
        let wanted = theme::parse_accent(general.accent_color.as_deref());
        let shown = self.accent.read(cx).value();
        if shown.map(theme::accent_text) != wanted.map(theme::accent_text) {
            self.accent.update(cx, |state, cx| match wanted {
                Some(color) => state.set_value(color, window, cx),
                None => state.clear_value(window, cx),
            });
        }
        for (select, wanted) in [(&self.ui_font, general.font_family), (&self.mono_font, general.mono_font_family)] {
            let wanted = wanted.map(SharedString::from);
            if select.read(cx).selected_value() != wanted.as_ref() {
                select.update(cx, |select, cx| match &wanted {
                    Some(name) => select.set_selected_value(name, window, cx),
                    None => select.set_selected_index(None, window, cx),
                });
            }
        }
    }

    fn lan_addresses(&mut self, cx: &App) -> Vec<Ipv4Addr> {
        if !base_bool(&models::base(cx), "allow-lan") {
            self.lan = None;
            return Vec::new();
        }
        match &self.lan {
            Some((at, addrs)) if at.elapsed() < LAN_REFRESH => addrs.clone(),
            _ => {
                let addrs = cm_platform::net::lan_ipv4();
                self.lan = Some((Instant::now(), addrs.clone()));
                addrs
            }
        }
    }

    fn toggle_desktop(&mut self, cx: &mut Context<Self>) {
        let Some(integrated) = self.desktop else { return };
        if self.desktop_task.is_some() {
            return;
        }
        let launcher = cx.global::<app::AppGlobal>().install.launcher.clone();
        let task = CoreTask::spawn(app::core(cx).rt(), async move {
            let result = tokio::task::spawn_blocking(move || set_desktop_integration(!integrated, &launcher))
                .await
                .map_err(|e| CoreError::internal(e.to_string()))?;
            result.map_err(|e| {
                CoreError::with_source(ErrorKind::Io, format!("cannot change the desktop integration: {e}"), e)
            })
        });
        self.desktop_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.desktop_task = None;
                // 集成后登记 URL scheme 失败时桌面文件已经写好了，以实际状态为准
                this.desktop = desktop_integrated(cx);
                cx.notify();
                match result {
                    Ok(()) if integrated => notify::success(t!("settings.general.desktop_removed"), cx),
                    Ok(()) => notify::success(t!("settings.general.desktop_added"), cx),
                    Err(e) => notify::core_error(&e, cx),
                }
            });
        }));
        cx.notify();
    }
}

/// AppImage 和 tar 包由用户选择是否集成到桌面，软件包自带桌面文件
fn desktop_integrated(cx: &App) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        use cm_platform::install::InstallKind;
        use cm_platform::scheme::{self, Integration};
        let install = &cx.global::<app::AppGlobal>().install;
        if matches!(install.kind, InstallKind::AppImage | InstallKind::Tar) {
            return Some(scheme::integration(&install.launcher) != Integration::None);
        }
    }
    let _ = cx;
    None
}

#[cfg(target_os = "linux")]
fn set_desktop_integration(enable: bool, launcher: &Path) -> std::io::Result<()> {
    use cm_platform::scheme;
    if !enable {
        return scheme::remove_integration();
    }
    scheme::integrate(launcher)?;
    scheme::ensure_registered(launcher)
}

/// 只有 Linux 有这一项
#[cfg(not(target_os = "linux"))]
fn set_desktop_integration(_: bool, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let lan = self.lan_addresses(cx);
        let anim = |page_ix| PageAnim { anim: self.jump_anim, page_ix };
        Settings::new("settings").state(&self.state).pages([
            general_page(self.desktop, anim(0), cx),
            sysproxy_page(anim(1), cx),
            network_page(&lan, anim(2), cx),
            tun_page(anim(3), cx),
            core_page(anim(4), cx),
            dns_page(anim(5), cx),
            appearance_page(self, anim(6), cx),
            tray_page(anim(7), cx),
            hotkeys_page(anim(8), cx),
            advanced_page(anim(9), cx),
            about_page(anim(10), cx),
        ])
    }
}

fn general_page(desktop: Option<bool>, anim: PageAnim, cx: &mut Context<SettingsPage>) -> SettingPage {
    let mut languages = vec![(SharedString::default(), SharedString::from(t!("settings.general.language_system")))];
    languages.extend(i18n::LANGUAGES.iter().map(|(code, name)| (SharedString::from(*code), SharedString::from(*name))));
    let language = SettingField::dropdown(
        languages,
        |cx| models::settings(cx).general.language.clone().unwrap_or_default().into(),
        |value, cx| {
            let language = Some(value.to_string()).filter(|v| !v.is_empty());
            models::update_settings(cx, Timing::Immediate, move |s| s.general.language = language.clone());
        },
    )
    .cursor_pointer();
    let start_page = SettingField::dropdown(
        Page::ALL.iter().map(|page| (page_value(*page), super::page_title(*page))).collect(),
        |cx| page_value(models::settings(cx).general.start_page),
        |value, cx| {
            if let Some(page) = Page::ALL.into_iter().find(|page| page_value(*page) == value) {
                models::update_settings(cx, Timing::Immediate, move |s| s.general.start_page = page);
            }
        },
    )
    .cursor_pointer();
    let page = anim.group(
        SettingPage::new(t!("settings.general.title").into_owned()).icon(Icon::from(Lucide::Settings2)),
        0,
        SettingGroup::new().items([
            SettingItem::new(t!("settings.general.language").into_owned(), language),
            SettingItem::new(
                t!("settings.general.close_behavior").into_owned(),
                choice(CLOSE_BEHAVIORS, |s| s.general.close_behavior, |s, v| s.general.close_behavior = v),
            ),
            SettingItem::new(
                t!("settings.general.silent_start").into_owned(),
                switch(|s| s.general.silent_start, |s, v| s.general.silent_start = v),
            )
            .description(t!("settings.general.silent_start_desc").into_owned()),
            SettingItem::new(
                t!("settings.general.autostart").into_owned(),
                switch(|s| s.general.autostart, |s, v| s.general.autostart = v),
            ),
            SettingItem::new(t!("settings.general.start_page").into_owned(), start_page)
                .description(t!("settings.general.start_page_desc").into_owned()),
            SettingItem::new(
                t!("settings.general.env_type").into_owned(),
                choice_by(ENV_TYPES, SharedString::from, |s| s.general.env_type, |s, v| s.general.env_type = v),
            )
            .description(t!("settings.general.env_type_desc").into_owned()),
        ]),
        cx,
    );
    let page = anim.group(page, 1, update_group(), cx);
    // 安装方式在运行期间不变，这一组要么一直有、要么一直没有
    match desktop {
        Some(integrated) => anim.group(page, 2, desktop_group(integrated, cx), cx),
        None => page,
    }
}

/// 应用更新检查（docs/07-platform.md §9）。只提示，下载由用户在发布页完成
fn update_group() -> SettingGroup {
    // 预发布版本不论选哪个渠道都检查 Alpha 渠道
    let channel_desc = if updater::is_prerelease() {
        "settings.general.update_channel_prerelease"
    } else {
        "settings.general.update_channel_desc"
    };
    SettingGroup::new().title(t!("settings.general.group_update").into_owned()).items([
        SettingItem::new(
            t!("settings.general.auto_check_update").into_owned(),
            switch(|s| s.general.auto_check_update, |s, v| s.general.auto_check_update = v),
        )
        .description(t!("settings.general.auto_check_update_desc").into_owned()),
        SettingItem::new(
            t!("settings.general.update_channel").into_owned(),
            choice(UPDATE_CHANNELS, |s| s.general.update_channel, |s, v| s.general.update_channel = v),
        )
        .description(t!(channel_desc).into_owned()),
    ])
}

fn desktop_group(integrated: bool, cx: &mut Context<SettingsPage>) -> SettingGroup {
    let page = cx.entity().downgrade();
    let (icon, label, description) = if integrated {
        (Lucide::MonitorX, "settings.general.desktop_remove", "settings.general.desktop_integrated")
    } else {
        (Lucide::MonitorDown, "settings.general.desktop_add", "settings.general.desktop_desc")
    };
    let field = SettingField::render(move |_, _, cx| {
        let busy = page.upgrade().is_some_and(|p| p.read(cx).desktop_task.is_some());
        let page = page.clone();
        Button::new("desktop-integration")
            .small()
            .outline()
            .icon(Icon::from(icon))
            .label(SharedString::from(t!(label)))
            .loading(busy)
            .disabled(busy)
            .when(!busy, |this| this.cursor_pointer())
            .on_click(move |_, _, cx| {
                let _ = page.update(cx, |this, cx| this.toggle_desktop(cx));
            })
    });
    SettingGroup::new().title(t!("settings.general.group_desktop").into_owned()).items([SettingItem::new(
        t!("settings.general.desktop").into_owned(),
        field,
    )
    .description(t!(description).into_owned())])
}

fn page_value(page: Page) -> SharedString {
    format!("{page:?}").into()
}

fn sysproxy_page(anim: PageAnim, cx: &App) -> SettingPage {
    let status = app::models(cx).sysproxy.read(cx).get().clone();
    let settings = models::settings(cx);
    let sp = &settings.system_proxy;
    let enable_desc = if let Some(error) = &status.error {
        error.clone()
    } else if status.no_port {
        t!("settings.sysproxy.no_port").into_owned()
    } else if !status.honored && status.backend.is_some() {
        t!("settings.sysproxy.not_honored").into_owned()
    } else {
        t!("settings.sysproxy.enable_desc").into_owned()
    };
    let guard_desc =
        if status.guard_paused { t!("settings.sysproxy.guard_paused") } else { t!("settings.sysproxy.guard_desc") };
    let enable =
        SettingField::switch(|cx| models::settings(cx).system_proxy.enable, app::set_system_proxy).cursor_pointer();
    let host = SettingField::input(
        |cx| models::settings(cx).system_proxy.host.clone().into(),
        |value, cx| {
            let host = value.trim().to_owned();
            models::update_settings_text(cx, move |s| s.system_proxy.host = host.clone());
        },
    );
    let guard_interval = SettingField::number_input(
        NumberFieldOptions { min: 5.0, max: 3600.0, step: 5.0 },
        |cx| f64::from(models::settings(cx).system_proxy.guard_interval),
        |value, cx| {
            let secs = value as u32;
            models::update_settings_text(cx, move |s| s.system_proxy.guard_interval = secs);
        },
    );
    anim.groups(
        SettingPage::new(t!("settings.sysproxy.title").into_owned()).icon(Icon::from(Lucide::Globe)),
        [
            SettingGroup::new().items([
                SettingItem::new(t!("settings.sysproxy.enable").into_owned(), enable)
                    .description(enable_desc)
                    .disabled(status.no_port && !sp.enable),
                SettingItem::new(
                    t!("settings.sysproxy.pac").into_owned(),
                    switch(|s| s.system_proxy.pac, |s, v| s.system_proxy.pac = v),
                )
                .description(t!("settings.sysproxy.pac_desc").into_owned()),
                SettingItem::new(t!("settings.sysproxy.pac_script").into_owned(), edit_button("edit-pac", edit_pac))
                    .description(t!("settings.sysproxy.pac_script_desc").into_owned())
                    .disabled(!sp.pac),
            ]),
            SettingGroup::new().title(t!("settings.sysproxy.group_manual").into_owned()).items([
                SettingItem::new(t!("settings.sysproxy.host").into_owned(), host).disabled(sp.pac),
                SettingItem::new(
                    t!("settings.sysproxy.default_bypass").into_owned(),
                    switch(|s| s.system_proxy.use_default_bypass, |s, v| s.system_proxy.use_default_bypass = v),
                )
                .description(t!("settings.sysproxy.default_bypass_desc").into_owned())
                .disabled(sp.pac),
                SettingItem::new(t!("settings.sysproxy.bypass").into_owned(), edit_button("edit-bypass", edit_bypass))
                    .description(list_summary(&sp.bypass, t!("settings.sysproxy.bypass_empty").into_owned()))
                    .disabled(sp.pac),
            ]),
            SettingGroup::new().title(t!("settings.sysproxy.group_guard").into_owned()).items([
                SettingItem::new(
                    t!("settings.sysproxy.guard").into_owned(),
                    switch(|s| s.system_proxy.guard, |s, v| s.system_proxy.guard = v),
                )
                .description(guard_desc.into_owned()),
                SettingItem::new(t!("settings.sysproxy.guard_interval").into_owned(), guard_interval)
                    .disabled(!sp.guard),
            ]),
        ],
        cx,
    )
}

/// 描述里列出前几项
fn list_summary(list: &[String], empty: String) -> String {
    const SHOWN: usize = 4;
    match list.len() {
        0 => empty,
        n if n <= SHOWN => list.join(", "),
        n => t!("settings.list_more", list = list[..SHOWN].join(", "), n = n - SHOWN).into_owned(),
    }
}

fn edit_pac(window: &mut Window, cx: &mut App) {
    TextDialog::new(t!("settings.sysproxy.pac_script"), models::settings(cx).system_proxy.pac_content.clone())
        .hint(t!("settings.sysproxy.pac_hint", placeholder = PORT_PLACEHOLDER))
        .language("javascript")
        .default_text(DEFAULT_PAC)
        .validate(|content, cx| app::core(cx).check_pac(content))
        .on_save(|content, cx| {
            models::update_settings(cx, Timing::Immediate, move |s| s.system_proxy.pac_content = content.clone());
        })
        .open(window, cx);
}

fn edit_bypass(window: &mut Window, cx: &mut App) {
    TextDialog::new(t!("settings.sysproxy.bypass"), models::settings(cx).system_proxy.bypass.join("\n"))
        .hint(t!("settings.sysproxy.bypass_hint"))
        .on_save(|text, cx| {
            let bypass = split_bypass(&text);
            models::update_settings(cx, Timing::Immediate, move |s| s.system_proxy.bypass = bypass.clone());
        })
        .open(window, cx);
}

/// 打开编辑对话框的按钮
fn edit_button(id: &'static str, open: fn(&mut Window, &mut App)) -> SettingField<SharedString> {
    button_field(id, Lucide::SquarePen, "common.edit", open)
}

/// 设置项右侧的按钮，`label` 是翻译键
fn button_field(
    id: &'static str,
    icon: Lucide,
    label: &'static str,
    on_click: fn(&mut Window, &mut App),
) -> SettingField<SharedString> {
    SettingField::render(move |options, _, _| {
        let disabled = options.is_disabled();
        Button::new(id)
            .small()
            .outline()
            .icon(Icon::from(icon))
            .label(SharedString::from(t!(label)))
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(move |_, window, cx| on_click(window, cx))
    })
}

/// 入站端口和内核的网络选项
fn network_page(lan: &[Ipv4Addr], anim: PageAnim, cx: &App) -> SettingPage {
    let lan_desc = if lan.is_empty() {
        t!("settings.network.allow_lan_desc")
    } else {
        let addresses = lan.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        t!("settings.network.allow_lan_addresses", addresses = addresses)
    };
    let log_level = SettingField::dropdown(
        CORE_LOG_LEVELS.iter().map(|l| (SharedString::from(*l), SharedString::from(*l))).collect(),
        |cx| base_str(&models::base(cx), "log-level").unwrap_or("info").to_owned().into(),
        |value, cx| {
            let level = value.to_string();
            models::update_base(cx, Timing::Immediate, move |b| {
                b.0.insert("log-level".into(), level.as_str().into());
            });
        },
    )
    .cursor_pointer();
    // redir / tproxy 只在 Linux 上可用
    let ports = PORTS.iter().filter(|p| cfg!(target_os = "linux") || !LINUX_ONLY_PORTS.contains(&p.key)).map(|port| {
        SettingItem::new(t!(port.title).into_owned(), port_field(port)).description(t!(port.desc).into_owned())
    });
    anim.groups(
        SettingPage::new(t!("settings.network.title").into_owned()).icon(Icon::from(Lucide::EthernetPort)),
        [
            SettingGroup::new().title(t!("settings.network.group_ports").into_owned()).items(ports),
            SettingGroup::new().title(t!("settings.network.group_general").into_owned()).items([
                SettingItem::new(t!("settings.network.allow_lan").into_owned(), base_switch("allow-lan"))
                    .description(lan_desc.into_owned()),
                SettingItem::new(t!("settings.network.ipv6").into_owned(), base_switch("ipv6"))
                    .description(t!("settings.network.ipv6_desc").into_owned()),
                SettingItem::new(t!("settings.network.unified_delay").into_owned(), base_switch("unified-delay"))
                    .description(t!("settings.network.unified_delay_desc").into_owned()),
                SettingItem::new(t!("settings.network.log_level").into_owned(), log_level),
            ]),
        ],
        cx,
    )
}

/// TUN 和它需要的服务（docs/03-service.md §7）
fn tun_page(anim: PageAnim, cx: &App) -> SettingPage {
    let run = app::models(cx).run.read(cx).get().clone();
    let available = app::models(cx).service.read(cx).available();
    let installed = !matches!(run.service, ServiceHealth::NotInstalled | ServiceHealth::Unknown);
    let status = if available {
        service::health_text(&run.service, run.service_version.as_deref())
    } else {
        t!("settings.tun.service_not_bundled").into_owned()
    };
    let tun = SettingField::switch(|cx| models::settings(cx).tun.enable, app::set_tun).cursor_pointer();
    let tun_desc = if run.tun_capable {
        t!("settings.tun.enable_desc")
    } else if available {
        t!("settings.tun.needs_service")
    } else {
        t!("core.tun_unavailable")
    };
    // 需要服务时点开关会先提示安装
    let tun_disabled = !run.tun_capable && !available && !models::settings(cx).tun.enable;
    anim.groups(
        SettingPage::new(t!("settings.tun.title").into_owned()).icon(Icon::from(Lucide::Waypoints)),
        [
            SettingGroup::new().title(t!("settings.tun.group_service").into_owned()).items([
                SettingItem::new(t!("settings.tun.service").into_owned(), service_status_field())
                    .description(status)
                    .disabled(!available),
                SettingItem::new(
                    t!("service.repair_title").into_owned(),
                    service_button("repair-service", ServiceAction::Repair, Lucide::Wrench, "service.repair"),
                )
                .description(t!("settings.tun.repair_desc").into_owned())
                .disabled(!available || !installed),
                SettingItem::new(
                    t!("service.uninstall_title").into_owned(),
                    service_button("uninstall-service", ServiceAction::Uninstall, Lucide::Trash, "service.uninstall"),
                )
                .description(t!("settings.tun.uninstall_desc").into_owned())
                .disabled(!available || !installed),
            ]),
            SettingGroup::new().title(t!("settings.tun.group_tun").into_owned()).items([SettingItem::new(
                t!("settings.tun.enable").into_owned(),
                tun,
            )
            .description(tun_desc.into_owned())
            .disabled(tun_disabled)]),
            tun_options_group(cx),
        ],
        cx,
    )
}

/// 协议栈、路由、DNS 劫持等，写在 clash-base 的 `tun` 下，订阅改不了（docs/07-platform.md §3）。
/// 没有设置的项按内核的默认值显示
fn tun_options_group(cx: &App) -> SettingGroup {
    let base = models::base(cx);
    let auto_route = tun_value(&base, "auto-route").and_then(Value::as_bool).unwrap_or(true);
    let hijack = match tun_value(&base, "dns-hijack") {
        None => t!("settings.tun.unset").into_owned(),
        Some(_) => list_summary(&tun_list(&base, "dns-hijack"), t!("settings.tun.dns_hijack_none").into_owned()),
    };
    let exclude =
        list_summary(&tun_list(&base, "route-exclude-address"), t!("settings.tun.route_exclude_none").into_owned());
    let strict_desc =
        if cfg!(windows) { t!("settings.tun.strict_route_desc_windows") } else { t!("settings.tun.strict_route_desc") };
    let stack = SettingField::dropdown(
        TUN_STACKS.iter().map(|(value, label)| (SharedString::from(*value), SharedString::from(*label))).collect(),
        |cx| {
            let base = models::base(cx);
            tun_value(&base, "stack").and_then(Value::as_str).unwrap_or("gvisor").to_ascii_lowercase().into()
        },
        |value, cx| models::update_base(cx, Timing::Immediate, tun_edit("stack", Some(value.to_string().into()))),
    )
    .cursor_pointer();
    let dns_mode = SettingField::dropdown(
        TUN_DNS_MODES
            .iter()
            .map(|(value, label_key)| (SharedString::from(*value), SharedString::from(t!(*label_key))))
            .collect(),
        |cx| {
            let base = models::base(cx);
            tun_value(&base, "dns-mode").and_then(Value::as_str).unwrap_or("hijack").to_ascii_lowercase().into()
        },
        |value, cx| models::update_base(cx, Timing::Immediate, tun_edit("dns-mode", Some(value.to_string().into()))),
    )
    .cursor_pointer();
    SettingGroup::new().title(t!("settings.tun.group_options").into_owned()).items([
        SettingItem::new(t!("settings.tun.stack").into_owned(), stack)
            .description(t!("settings.tun.stack_desc").into_owned()),
        SettingItem::new(t!("settings.tun.device").into_owned(), tun_device_field())
            .description(t!("settings.tun.device_desc").into_owned()),
        SettingItem::new(t!("settings.tun.auto_route").into_owned(), tun_switch("auto-route", true))
            .description(t!("settings.tun.auto_route_desc").into_owned()),
        SettingItem::new(t!("settings.tun.strict_route").into_owned(), tun_switch("strict-route", false))
            .description(strict_desc.into_owned())
            .disabled(!auto_route),
        SettingItem::new(
            t!("settings.tun.auto_detect_interface").into_owned(),
            tun_switch("auto-detect-interface", true),
        )
        .description(t!("settings.tun.auto_detect_interface_desc").into_owned()),
        SettingItem::new(t!("settings.tun.dns_mode").into_owned(), dns_mode)
            .description(t!("settings.tun.dns_mode_desc").into_owned()),
        SettingItem::new(t!("settings.tun.dns_hijack").into_owned(), edit_button("edit-dns-hijack", edit_dns_hijack))
            .description(hijack),
        SettingItem::new(t!("settings.tun.mtu").into_owned(), tun_mtu_field())
            .description(t!("settings.tun.mtu_desc", min = TUN_MTU.start(), max = TUN_MTU.end()).into_owned()),
        SettingItem::new(
            t!("settings.tun.route_exclude").into_owned(),
            edit_button("edit-route-exclude", edit_route_exclude),
        )
        .description(exclude)
        .disabled(!auto_route),
    ])
}

/// mihomo 的协议栈，大小写不敏感
const TUN_STACKS: [(&str, &str); 3] = [("mixed", "Mixed"), ("gvisor", "gVisor"), ("system", "System")];
/// mihomo 的 TUN DNS 接管模式
const TUN_DNS_MODES: [(&str, &str); 3] = [
    ("hijack", "settings.tun.dns_mode_hijack"),
    ("native", "settings.tun.dns_mode_native"),
    ("disabled", "settings.tun.dns_mode_disabled"),
];
/// IPv6 要求至少 1280
const TUN_MTU: std::ops::RangeInclusive<u32> = 1280..=65535;
/// mihomo 没有设置 MTU 时用的值
const TUN_DEFAULT_MTU: u64 = 9000;
/// Linux 的网卡名最长 15 字节
const TUN_DEVICE_MAX: usize = 15;

fn tun_value<'a>(base: &'a ClashBase, key: &str) -> Option<&'a Value> {
    base.get("tun").and_then(Value::as_mapping).and_then(|tun| tun.get(key))
}

fn tun_list(base: &ClashBase, key: &str) -> Vec<String> {
    let items = tun_value(base, key).and_then(Value::as_sequence).map(Vec::as_slice).unwrap_or_default();
    items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()
}

/// 改 clash-base 里 `tun` 下的一项，`None` 删除
fn tun_edit(key: &'static str, value: Option<Value>) -> impl Fn(&mut ClashBase) + Send + Sync + 'static {
    move |b| {
        let tun = yaml::mapping_mut(&mut b.0, "tun");
        match value.clone() {
            Some(value) => {
                tun.insert(key.into(), value);
            }
            None => {
                tun.shift_remove(key);
            }
        }
    }
}

fn tun_switch(key: &'static str, default: bool) -> SettingField<bool> {
    SettingField::switch(
        move |cx| tun_value(&models::base(cx), key).and_then(Value::as_bool).unwrap_or(default),
        move |value, cx| models::update_base(cx, Timing::Immediate, tun_edit(key, Some(value.into()))),
    )
    .cursor_pointer()
}

/// 留空删除，由内核决定
fn tun_device_field() -> SettingField<SharedString> {
    SettingField::render(|options, window, cx| {
        let value = tun_value(&models::base(cx), "device").and_then(Value::as_str).unwrap_or_default().to_owned();
        let input = CommitInput {
            key: "tun-device".into(),
            value: value.into(),
            live: false,
            normalize: |text| {
                let text = text.trim();
                valid_device(text).then(|| text.to_owned().into())
            },
        }
        .build(
            window,
            cx,
            |input| input.placeholder(t!("settings.tun.device_auto").into_owned()),
            |value, cx| {
                let device = (!value.is_empty()).then(|| Value::from(value.to_string()));
                models::update_base(cx, Timing::Immediate, tun_edit("device", device));
            },
        );
        Input::new(&input).with_size(options.size()).w_40().disabled(options.is_disabled())
    })
}

fn valid_device(name: &str) -> bool {
    name.len() <= TUN_DEVICE_MAX && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn tun_mtu_field() -> SettingField<SharedString> {
    SettingField::render(|options, window, cx| {
        let mtu = tun_value(&models::base(cx), "mtu").and_then(Value::as_u64).unwrap_or(TUN_DEFAULT_MTU);
        let input = CommitInput {
            key: "tun-mtu".into(),
            value: mtu.to_string().into(),
            live: true,
            normalize: |text| {
                text.trim().parse::<u32>().ok().filter(|m| TUN_MTU.contains(m)).map(|m| m.to_string().into())
            },
        }
        .build(
            window,
            cx,
            |input| input.step(1.0).min(f64::from(*TUN_MTU.start())).max(f64::from(*TUN_MTU.end())),
            |value, cx| {
                if let Ok(mtu) = value.parse::<u32>() {
                    models::update_base_text(cx, tun_edit("mtu", Some(mtu.into())));
                }
            },
        );
        NumberInput::new(&input).with_size(options.size()).w_32().disabled(options.is_disabled())
    })
}

/// 列表为空时不劫持，和没有设置（内核默认劫持）不同，所以保存空列表
fn edit_dns_hijack(window: &mut Window, cx: &mut App) {
    TextDialog::new(t!("settings.tun.dns_hijack"), tun_list(&models::base(cx), "dns-hijack").join("\n"))
        .hint(t!("settings.tun.dns_hijack_hint"))
        .default_text("any:53\ntcp://any:53")
        .validate(|text, cx| check_lines(&text, valid_hijack, "settings.tun.invalid_hijack", cx))
        .on_save(|text, cx| {
            let list = lines(&text).into_iter().map(Value::from).collect();
            models::update_base(cx, Timing::Immediate, tun_edit("dns-hijack", Some(Value::Sequence(list))));
        })
        .open(window, cx);
}

/// `[tcp://|udp://]地址:端口`，地址可以写 any
fn valid_hijack(text: &str) -> bool {
    let addr = text.strip_prefix("tcp://").or_else(|| text.strip_prefix("udp://")).unwrap_or(text);
    let addr = match addr.strip_prefix("any:") {
        Some(port) => format!("0.0.0.0:{port}"),
        None => addr.to_owned(),
    };
    addr.parse::<SocketAddr>().is_ok_and(|a| a.port() != 0)
}

fn edit_route_exclude(window: &mut Window, cx: &mut App) {
    let list = tun_list(&models::base(cx), "route-exclude-address");
    TextDialog::new(t!("settings.tun.route_exclude"), list.join("\n"))
        .hint(t!("settings.tun.route_exclude_hint"))
        .presets(route_exclude_presets())
        .validate(|text, cx| check_lines(&text, |line| parse_cidr(line).is_some(), "settings.tun.invalid_cidr", cx))
        .on_save(|text, cx| {
            let list = cidr_list(&text);
            let value = (!list.is_empty()).then(|| Value::Sequence(list.into_iter().map(Value::from).collect()));
            models::update_base(cx, Timing::Immediate, tun_edit("route-exclude-address", value));
        })
        .open(window, cx);
}

/// 常见的会被 auto-route 影响的网段（docs/07-platform.md §3）
fn route_exclude_presets() -> Vec<Preset> {
    let mut presets = vec![
        Preset { label: "Docker".into(), lines: vec!["172.17.0.0/16".into()] },
        Preset { label: "Tailscale".into(), lines: vec!["100.64.0.0/10".into(), "fd7a:115c:a1e0::/48".into()] },
    ];
    let lan = cm_platform::net::lan_ipv4_networks();
    if !lan.is_empty() {
        presets.push(Preset { label: t!("settings.tun.preset_lan").into_owned().into(), lines: lan });
    }
    presets
}

/// `地址/前缀`；单个地址补上 /32 或 /128
fn parse_cidr(text: &str) -> Option<String> {
    let (ip, prefix) = match text.split_once('/') {
        Some((ip, prefix)) if prefix.bytes().all(|b| b.is_ascii_digit()) => (ip, Some(prefix.parse::<u8>().ok()?)),
        Some(_) => return None,
        None => (text, None),
    };
    let ip: IpAddr = ip.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let prefix = prefix.unwrap_or(max);
    (prefix <= max).then(|| format!("{ip}/{prefix}"))
}

/// 每行一个网段，规范写法后去掉重复，跳过不合法的行
fn cidr_list(text: &str) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    for cidr in lines(text).iter().filter_map(|line| parse_cidr(line)) {
        if !list.contains(&cidr) {
            list.push(cidr);
        }
    }
    list
}

/// 每行都合法时通过，否则指出第一个不合法的行。`error` 是带 `line` 参数的翻译键
fn check_lines(text: &str, valid: fn(&str) -> bool, error: &str, cx: &App) -> CoreTask<()> {
    let result = match lines(text).into_iter().find(|line| !valid(line)) {
        None => Ok(()),
        Some(line) => Err(CoreError::new(ErrorKind::Settings, t!(error, line = line).into_owned())),
    };
    CoreTask::ready(app::core(cx).rt(), result)
}

/// 服务状态的主要操作（安装、更新、授权、修复）和重新检查
fn service_status_field() -> SettingField<SharedString> {
    SettingField::render(|options, _, cx| {
        let run = app::models(cx).run.read(cx).get().clone();
        let model = app::models(cx).service.clone();
        let manager = model.read(cx);
        let disabled = options.is_disabled() || manager.busy();
        let (running, checking) = (manager.running(), manager.checking());
        let primary = service::primary_action(&run).map(|(action, label)| {
            Button::new("service-primary")
                .small()
                .primary()
                .label(SharedString::from(t!(label)))
                .loading(running == Some(action))
                .disabled(disabled)
                .when(!disabled, |this| this.cursor_pointer())
                .on_click(move |_, _, cx| service::confirm(action, cx))
        });
        let check = Button::new("check-service")
            .small()
            .ghost()
            .icon(Icon::from(Lucide::RefreshCw))
            .loading_icon(Icon::from(Lucide::RefreshCw))
            .tooltip(SharedString::from(t!("settings.tun.check_service")))
            .loading(checking)
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.check(false, cx)));
        h_flex().gap_2().children(primary).child(check)
    })
}

fn service_button(
    id: &'static str,
    action: ServiceAction,
    icon: Lucide,
    label: &'static str,
) -> SettingField<SharedString> {
    SettingField::render(move |options, _, cx| {
        let manager = app::models(cx).service.read(cx);
        let disabled = options.is_disabled() || manager.busy();
        Button::new(id)
            .small()
            .outline()
            .icon(Icon::from(icon))
            .label(SharedString::from(t!(label)))
            .loading(manager.running() == Some(action))
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(move |_, _, cx| service::confirm(action, cx))
    })
}

/// 端口号、随机端口按钮和开关。端口被占用时由 AppCore 在下发前发现，提示后恢复原值。
fn port_field(port: &'static InboundPort) -> SettingField<SharedString> {
    SettingField::render(move |options, window, cx| {
        let enabled = (port.enabled)(&models::settings(cx).core.ports);
        let input = port_input(port.key, window, cx);
        let disabled = options.is_disabled();
        h_flex()
            .gap_2()
            .child(NumberInput::new(&input).with_size(options.size()).w_32().disabled(disabled))
            .child(
                Button::new((port.key, 0usize))
                    .ghost()
                    .with_size(options.size())
                    .icon(Icon::from(Lucide::Dices))
                    .tooltip(SharedString::from(t!("settings.network.random_port")))
                    .disabled(disabled)
                    .when(!disabled, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| set_random_port(port.key, cx)),
            )
            .child(
                Switch::new((port.key, 1usize))
                    .cursor_pointer()
                    .checked(enabled)
                    .with_size(options.size())
                    .disabled(disabled)
                    .on_click(move |checked, _, cx| {
                        let checked = *checked;
                        models::update_settings(cx, Timing::Immediate, move |s| {
                            (port.set_enabled)(&mut s.core.ports, checked);
                        });
                    }),
            )
    })
}

fn port_input(key: &'static str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    let port = models::base(cx).port(key).unwrap_or(0);
    CommitInput {
        key: format!("port-input-{key}"),
        value: port.to_string().into(),
        live: true,
        normalize: |text| text.trim().parse::<u16>().ok().filter(|p| *p != 0).map(|p| p.to_string().into()),
    }
    .build(
        window,
        cx,
        |input| input.step(1.0).min(1.0).max(65535.0),
        move |value, cx| {
            if let Ok(port) = value.parse::<u16>() {
                models::update_base_text(cx, move |b| {
                    b.0.insert(key.into(), port.into());
                });
            }
        },
    )
}

/// 输入合法时才保存的输入框，按 `key` 保存在窗口里。
/// 输入到一半的值（空、超出范围）不保存，也不会被冲掉，离开输入框时才恢复成已保存的值；
/// 保存的值从别处改变（例如被回滚）时同步显示。
/// 状态只在每帧都渲染时保留：设置项滚出视野后会丢弃，没保存的输入随之丢失。
struct CommitInput {
    key: String,
    /// 当前保存的值
    value: SharedString,
    /// 边输入边保存；否则按回车或离开输入框时保存
    live: bool,
    /// 合法时返回要保存的值
    normalize: fn(&str) -> Option<SharedString>,
}

struct CommitInputState {
    input: Entity<InputState>,
    /// 最近一次保存或同步的值
    value: SharedString,
    _subscription: Subscription,
}

impl CommitInput {
    fn build(
        self,
        window: &mut Window,
        cx: &mut App,
        init: impl FnOnce(InputState) -> InputState,
        save: impl Fn(SharedString, &mut App) + 'static,
    ) -> Entity<InputState> {
        let Self { key, value, live, normalize } = self;
        let state = window.use_keyed_state(SharedString::from(key), cx, |window, cx| {
            let input = cx.new(|cx| init(InputState::new(window, cx).default_value(value.clone())));
            let subscription =
                cx.subscribe_in(&input, window, move |state: &mut CommitInputState, input, event, window, cx| {
                    let commit = match event {
                        InputEvent::Change => live,
                        InputEvent::PressEnter { .. } | InputEvent::Blur => true,
                        InputEvent::Focus => false,
                    };
                    if !commit {
                        return;
                    }
                    let text = input.read(cx).value();
                    let shown = match normalize(&text) {
                        Some(value) => {
                            if value != state.value {
                                state.value = value.clone();
                                save(value.clone(), cx);
                            }
                            value
                        }
                        None if matches!(event, InputEvent::Blur) => state.value.clone(),
                        None => return,
                    };
                    // 输入时不改动文字，回车或离开时才显示规范后的值
                    if !matches!(event, InputEvent::Change) && shown != text {
                        input.update(cx, |input, cx| input.set_value(shown, window, cx));
                    }
                });
            CommitInputState { input, value: value.clone(), _subscription: subscription }
        });
        state.update(cx, |state, cx| {
            if state.value != value {
                state.value = value.clone();
                state.input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        });
        state.read(cx).input.clone()
    }
}

/// 避开其他入站和外部控制器的端口
fn set_random_port(key: &'static str, cx: &mut App) {
    let base = models::base(cx);
    let mut taken: Vec<u16> = PORTS.iter().filter(|p| p.key != key).filter_map(|p| base.port(p.key)).collect();
    if let Ok((_, port)) = parse_listen(&models::settings(cx).core.external_controller.listen) {
        taken.push(port);
    }
    match random_port(&base.0, &taken) {
        Some(port) => models::update_base(cx, Timing::Immediate, move |b| {
            b.0.insert(key.into(), port.into());
        }),
        None => notify::warning(t!("settings.network.random_port_failed"), cx),
    }
}

fn core_page(anim: PageAnim, cx: &App) -> SettingPage {
    let run = app::models(cx).run.read(cx).get().clone();
    let (state_key, error) = match &run.core {
        CoreState::Stopped => ("core.stopped", None),
        CoreState::Starting { .. } => ("core.starting", None),
        CoreState::Running { .. } => ("core.running", None),
        CoreState::Reloading { .. } => ("core.reloading", None),
        CoreState::Stopping => ("core.stopping", None),
        CoreState::Crashed { error, .. } => ("core.crashed", Some(error)),
        CoreState::Failed { error, .. } => ("core.failed", Some(error)),
    };
    let mut running_desc = t!(state_key).into_owned();
    if let Some(error) = error {
        running_desc = format!("{running_desc} — {}: {}", notify::error_title(error), error.detail);
    }
    let busy = matches!(run.core, CoreState::Starting { .. } | CoreState::Stopping);
    let running = SettingField::switch(
        |cx| {
            let run = app::models(cx).run.read(cx).get();
            run.core.is_running() || matches!(run.core, CoreState::Starting { .. })
        },
        set_core_running,
    )
    .cursor_pointer();
    let mut version = SettingItem::new(
        t!("settings.core.version").into_owned(),
        text_field(run.core_version.clone().unwrap_or_else(|| "—".to_owned())),
    );
    if let Some(path) = &run.core_path {
        version = version.description(path.display().to_string());
    }
    let restart = SettingField::render(|_, _, cx| {
        let run = app::models(cx).run.read(cx).get();
        let busy = matches!(run.core, CoreState::Starting { .. } | CoreState::Stopping | CoreState::Reloading { .. });
        Button::new("restart-core")
            .small()
            .icon(Icon::from(Lucide::RotateCw))
            .loading_icon(Icon::from(Lucide::RotateCw))
            .label(SharedString::from(t!("settings.core.restart_button")))
            .loading(busy)
            .disabled(busy)
            .when(!busy, |this| this.cursor_pointer())
            .on_click(|_, _, cx| app::run(Command::RestartCore, cx))
    });

    let upgrade_busy = app::models(cx).upgrade.read(cx).busy();
    let channel_items = CORE_CHANNELS.iter().map(|(_, key)| (SharedString::from(*key), t!(*key).into())).collect();
    let channel = SettingField::dropdown(
        channel_items,
        |cx| {
            let value = models::settings(cx).core.channel;
            CORE_CHANNELS.iter().find(|(o, _)| *o == value).map(|(_, key)| SharedString::from(*key)).unwrap_or_default()
        },
        |key, cx| {
            if let Some(&(value, _)) = CORE_CHANNELS.iter().find(|(_, k)| *k == key.as_ref()) {
                let upgrade = app::models(cx).upgrade.clone();
                upgrade.update(cx, |upgrade, cx| upgrade.switch_channel(value, cx));
            }
        },
    )
    .cursor_pointer();

    anim.groups(
        SettingPage::new(t!("settings.core.title").into_owned()).icon(Icon::from(Lucide::Cpu)),
        [
            SettingGroup::new().title(t!("settings.core.group_runtime").into_owned()).items([
                SettingItem::new(t!("settings.core.running").into_owned(), running)
                    .description(running_desc)
                    .disabled(busy),
                SettingItem::new(t!("settings.core.channel").into_owned(), channel)
                    .description(t!("settings.core.channel_desc").into_owned())
                    .disabled(busy || upgrade_busy),
                version,
                upgrade_item(cx),
                SettingItem::new(t!("settings.core.restart").into_owned(), restart),
            ]),
            SettingGroup::new().title(t!("settings.core.geo").into_owned()).items([
                geo_item(cx),
                SettingItem::new(t!("settings.core.geo_auto_update").into_owned(), base_switch("geo-auto-update"))
                    .description(t!("settings.core.geo_auto_update_desc").into_owned()),
            ]),
            controller_group(cx),
            web_ui_group(cx),
        ],
        cx,
    )
}

/// 外部控制器（docs/02-core.md §7.2）。应用自己始终通过本地 socket 控制内核。
fn controller_group(cx: &App) -> SettingGroup {
    let ec = &models::settings(cx).core.external_controller;
    let enable = SettingField::switch(|cx| models::settings(cx).core.external_controller.enable, set_controller)
        .cursor_pointer();
    let listen = SettingField::render(|options, window, cx| {
        let value = models::settings(cx).core.external_controller.listen.clone();
        let input = CommitInput {
            key: "controller-listen".into(),
            value: value.into(),
            live: false,
            normalize: |text| {
                let text = text.trim();
                parse_listen(text).is_ok().then(|| text.to_owned().into())
            },
        }
        .build(
            window,
            cx,
            |input| input.placeholder("127.0.0.1:9097"),
            |value, cx| {
                let listen = value.to_string();
                models::update_settings(cx, Timing::Immediate, move |s| {
                    s.core.external_controller.listen = listen.clone()
                });
            },
        );
        Input::new(&input).with_size(options.size()).w_64().disabled(options.is_disabled())
    });
    let secret = SettingField::render(|options, window, cx| {
        let value = models::settings(cx).core.external_controller.secret.clone();
        let input = CommitInput {
            key: "controller-secret".into(),
            value: value.into(),
            live: false,
            normalize: |text| Some(text.trim().to_owned().into()),
        }
        .build(
            window,
            cx,
            |input| input.masked(true),
            |value, cx| {
                let secret = value.to_string();
                models::update_settings(cx, Timing::Immediate, move |s| {
                    s.core.external_controller.secret = secret.clone()
                });
            },
        );
        let disabled = options.is_disabled();
        h_flex()
            .gap_1()
            .child(Input::new(&input).with_size(options.size()).w_56().mask_toggle().disabled(disabled))
            .child(
                Button::new("copy-secret")
                    .ghost()
                    .with_size(options.size())
                    .icon(Icon::from(Lucide::Copy))
                    .tooltip(SharedString::from(t!("common.copy")))
                    .disabled(disabled)
                    .when(!disabled, |this| this.cursor_pointer())
                    .on_click(|_, _, cx| {
                        let secret = models::settings(cx).core.external_controller.secret.clone();
                        cx.write_to_clipboard(ClipboardItem::new_string(secret));
                        notify::success(t!("settings.core.secret_copied"), cx);
                    }),
            )
            .child(
                Button::new("regenerate-secret")
                    .ghost()
                    .with_size(options.size())
                    .icon(Icon::from(Lucide::RefreshCw))
                    .tooltip(SharedString::from(t!("settings.core.secret_regenerate")))
                    .disabled(disabled)
                    .when(!disabled, |this| this.cursor_pointer())
                    .on_click(|_, _, cx| {
                        let secret = generate_secret();
                        models::update_settings(cx, Timing::Immediate, move |s| {
                            s.core.external_controller.secret = secret.clone();
                        });
                    }),
            )
    });
    let secret_desc =
        if ec.secret.is_empty() { t!("settings.core.secret_empty") } else { t!("settings.core.secret_desc") };
    SettingGroup::new().title(t!("settings.core.group_controller").into_owned()).items([
        SettingItem::new(t!("settings.core.controller").into_owned(), enable)
            .description(t!("settings.core.controller_desc").into_owned()),
        SettingItem::new(t!("settings.core.controller_listen").into_owned(), listen)
            .description(t!("settings.core.controller_listen_desc").into_owned())
            .disabled(!ec.enable),
        SettingItem::new(t!("settings.core.secret").into_owned(), secret)
            .description(secret_desc.into_owned())
            .disabled(!ec.enable),
        SettingItem::new(t!("settings.core.cors").into_owned(), edit_button("edit-cors", edit_cors))
            .description(list_summary(&ec.cors_origins, t!("settings.core.cors_empty").into_owned()))
            .disabled(!ec.enable),
    ])
}

/// 开启时没有密钥就生成一个
fn set_controller(enable: bool, cx: &mut App) {
    // 闭包要执行两次且结果相同，所以在外面生成
    let secret = generate_secret();
    models::update_settings(cx, Timing::Immediate, move |s| {
        let ec = &mut s.core.external_controller;
        ec.enable = enable;
        if enable && ec.secret.is_empty() {
            ec.secret = secret.clone();
        }
    });
}

fn edit_cors(window: &mut Window, cx: &mut App) {
    let origins = &models::settings(cx).core.external_controller.cors_origins;
    TextDialog::new(t!("settings.core.cors"), origins.join("\n"))
        .hint(t!("settings.core.cors_hint"))
        .default_text(ExternalController::default().cors_origins.join("\n"))
        .on_save(|text, cx| {
            let origins = lines(&text);
            models::update_settings(cx, Timing::Immediate, move |s| {
                s.core.external_controller.cors_origins = origins.clone();
            });
        })
        .open(window, cx);
}

/// Web 面板：列表的编辑按钮，然后每个面板一项。放在页面最后，项数可以变化。
fn web_ui_group(cx: &App) -> SettingGroup {
    let settings = models::settings(cx);
    let enabled = settings.core.external_controller.enable;
    let list_desc = if enabled {
        t!("settings.core.web_ui_list_desc", n = settings.core.web_ui_list.len())
    } else {
        t!("settings.core.web_ui_disabled")
    };
    let panels = settings.core.web_ui_list.iter().enumerate().map(|(ix, template)| {
        let url = template.clone();
        let open = SettingField::render(move |options, _, _| {
            let template = url.clone();
            let disabled = options.is_disabled();
            Button::new(("open-web-ui", ix))
                .small()
                .outline()
                .icon(Icon::from(Lucide::ExternalLink))
                .label(SharedString::from(t!("common.open")))
                .disabled(disabled)
                .when(!disabled, |this| this.cursor_pointer())
                .on_click(move |_, _, cx| {
                    if let Some(url) = web_ui_url(&template, &models::settings(cx).core.external_controller) {
                        cx.open_url(&url);
                    }
                })
        });
        SettingItem::new(web_ui_name(template), open).description(template.clone()).disabled(!enabled)
    });
    SettingGroup::new().title(t!("settings.core.group_web_ui").into_owned()).items(
        std::iter::once(
            SettingItem::new(t!("settings.core.web_ui_list").into_owned(), edit_button("edit-web-ui", edit_web_ui))
                .description(list_desc.into_owned()),
        )
        .chain(panels),
    )
}

fn edit_web_ui(window: &mut Window, cx: &mut App) {
    TextDialog::new(t!("settings.core.web_ui_list"), models::settings(cx).core.web_ui_list.join("\n"))
        .hint(t!("settings.core.web_ui_hint"))
        .default_text(CoreSettings::default().web_ui_list.join("\n"))
        .on_save(|text, cx| save_web_ui_list(&text, cx))
        .open(window, cx);
}

/// 同时把面板网页的来源加入 CORS，否则面板无法从浏览器访问控制器
fn save_web_ui_list(text: &str, cx: &mut App) {
    let list = lines(text);
    models::update_settings(cx, Timing::Immediate, move |s| {
        let origins = &mut s.core.external_controller.cors_origins;
        for origin in list.iter().filter_map(|url| web_ui_origin(url)) {
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        s.core.web_ui_list = list.clone();
    });
}

/// 面板名：域名加路径，例如 metacubex.github.io/metacubexd
fn web_ui_name(template: &str) -> String {
    match url::Url::parse(template) {
        Ok(url) if url.host_str().is_some() => {
            format!("{}{}", url.host_str().unwrap_or_default(), url.path().trim_end_matches('/'))
        }
        _ => template.to_owned(),
    }
}

/// 面板网页的来源，用于 CORS
fn web_ui_origin(template: &str) -> Option<String> {
    let url = url::Url::parse(template).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

/// 把模板中的 `%host`、`%port`、`%secret` 换成控制器的地址、端口和密钥
fn web_ui_url(template: &str, controller: &ExternalController) -> Option<String> {
    let (host, port) = parse_listen(&controller.listen).ok()?;
    // 监听所有地址时用回环地址访问
    let host = match host {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        host => host,
    };
    let secret: String = url::form_urlencoded::byte_serialize(controller.secret.as_bytes()).collect();
    Some(template.replace("%host", host).replace("%port", &port.to_string()).replace("%secret", &secret))
}

/// 每行一项，去掉空行和重复
fn lines(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !items.iter().any(|i| i == line) {
            items.push(line.to_owned());
        }
    }
    items
}

/// 检查更新；有新版本时换成升级按钮，下载期间显示进度和取消按钮
fn upgrade_item(cx: &App) -> SettingItem {
    let upgrade = app::models(cx).upgrade.read(cx);
    let update = current_update(cx);
    let description = match upgrade.progress() {
        UpgradeProgress::Checking => t!("settings.core.upgrade_checking"),
        UpgradeProgress::Downloading { version, received, total } => {
            let progress = match total {
                Some(total) => format!("{} / {}", fmt::bytes(*received), fmt::bytes(*total)),
                None => fmt::bytes(*received),
            };
            t!("settings.core.upgrade_downloading", version = version, progress = progress)
        }
        UpgradeProgress::Installing { version } => t!("settings.core.upgrade_installing", version = version),
        UpgradeProgress::Authorizing { version } => t!("settings.core.upgrade_authorizing", version = version),
        UpgradeProgress::Idle => match update {
            Some(u) if u.available() => t!("settings.core.upgrade_available", version = u.latest),
            Some(u) => t!("settings.core.up_to_date", version = u.latest),
            None => t!("settings.core.upgrade_desc"),
        },
    };
    let field = SettingField::render(|_, _, cx| {
        let model = app::models(cx).upgrade.clone();
        let upgrade = model.read(cx);
        if let UpgradeProgress::Downloading { received, total, .. } = upgrade.progress() {
            let percent = total.filter(|t| *t > 0).map_or(0.0, |t| *received as f32 / t as f32 * 100.0);
            return h_flex()
                .gap_2()
                .child(spinner().xsmall())
                .child(div().w_32().child(Progress::new("core-upgrade-progress").xsmall().value(percent)))
                .child(
                    Button::new("cancel-core-upgrade")
                        .xsmall()
                        .ghost()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Close))
                        .tooltip(SharedString::from(t!("common.cancel")))
                        .on_click(move |_, _, cx| model.update(cx, |upgrade, cx| upgrade.cancel(cx))),
                )
                .into_any_element();
        }
        let busy = upgrade.busy();
        let available = current_update(cx).is_some_and(CoreUpdate::available);
        let button = if available {
            Button::new("upgrade-core")
                .primary()
                .icon(Icon::from(Lucide::Download))
                .label(SharedString::from(t!("settings.core.upgrade_button")))
        } else {
            Button::new("check-core-update")
                .icon(Icon::from(Lucide::RefreshCw))
                .loading_icon(Icon::from(Lucide::RefreshCw))
                .label(SharedString::from(t!("settings.core.upgrade_check")))
        };
        button
            .small()
            .loading(busy)
            .disabled(busy)
            .when(!busy, |this| this.cursor_pointer())
            .on_click(move |_, _, cx| {
                model.update(cx, |upgrade, cx| if available { upgrade.install(cx) } else { upgrade.check(cx) })
            })
            .into_any_element()
    });
    SettingItem::new(t!("settings.core.upgrade").into_owned(), field).description(description.into_owned())
}

/// 工作目录里的 geo 数据：缺少的文件、更新时间或者下载进度，以及导入、更新按钮
fn geo_item(cx: &App) -> SettingItem {
    let geo = app::models(cx).geo.read(cx);
    let status = geo.status();
    let description = match geo.progress() {
        GeoProgress::Downloading { file, index, count, received, total } => {
            let progress = match total {
                Some(total) => format!("{} / {}", fmt::bytes(*received), fmt::bytes(*total)),
                None => fmt::bytes(*received),
            };
            t!("settings.core.geo_downloading", file = file, index = index + 1, count = count, progress = progress)
        }
        GeoProgress::Importing => t!("settings.core.geo_importing"),
        GeoProgress::Idle if status.is_empty() => t!("settings.core.geo_desc"),
        GeoProgress::Idle => match app::geo::oldest(status) {
            Some(oldest) => t!("settings.core.geo_ready", ago = fmt::ago(oldest, SystemTime::now())),
            None => {
                let missing: Vec<_> = status.iter().filter(|s| s.present.is_none()).map(|s| s.file.name).collect();
                t!("settings.core.geo_missing", files = missing.join(", "))
            }
        },
    };
    let field = SettingField::render(|_, _, cx| {
        let model = app::models(cx).geo.clone();
        let geo = model.read(cx);
        if let GeoProgress::Downloading { received, total, .. } = geo.progress() {
            let percent = total.filter(|t| *t > 0).map_or(0.0, |t| *received as f32 / t as f32 * 100.0);
            return h_flex()
                .gap_2()
                .child(spinner().xsmall())
                .child(div().w_32().child(Progress::new("geo-progress").xsmall().value(percent)))
                .when(geo.cancellable(), |this| {
                    this.child(
                        Button::new("cancel-geo")
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Close))
                            .tooltip(SharedString::from(t!("common.cancel")))
                            .on_click(move |_, _, cx| model.update(cx, |geo, cx| geo.cancel(cx))),
                    )
                })
                .into_any_element();
        }
        let busy = geo.busy();
        let importing = matches!(geo.progress(), GeoProgress::Importing);
        let import = model.clone();
        h_flex()
            .gap_2()
            .child(
                Button::new("import-geo")
                    .small()
                    .outline()
                    .icon(Icon::from(Lucide::FileUp))
                    .label(SharedString::from(t!("settings.core.geo_import")))
                    .loading(importing)
                    .disabled(busy)
                    .when(!busy, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| import.update(cx, |geo, cx| geo.pick_files(cx))),
            )
            .child(
                Button::new("update-geo")
                    .small()
                    .icon(Icon::from(Lucide::Download))
                    .label(SharedString::from(t!("settings.core.geo_update")))
                    .loading(busy && !importing)
                    .disabled(busy)
                    .when(!busy, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| model.update(cx, |geo, cx| geo.update_all(cx))),
            )
            .into_any_element()
    });
    SettingItem::new(t!("settings.core.geo_files").into_owned(), field).description(description.into_owned())
}

/// 最近一次检查的结果；之后切换了渠道就作废
fn current_update(cx: &App) -> Option<&CoreUpdate> {
    let channel = models::settings(cx).core.channel;
    app::models(cx).upgrade.read(cx).update().filter(|u| u.channel == channel)
}

/// DNS 覆写（docs/04-config.md §7）
fn dns_page(anim: PageAnim, cx: &App) -> SettingPage {
    let config = app::models(cx).dns.read(cx).get().clone();
    let toggle = SettingField::render(|options, _, cx| {
        let enabled = models::settings(cx).dns.enable_override;
        let disabled = options.is_disabled();
        Switch::new("dns-override")
            .checked(enabled)
            .with_size(options.size())
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(|checked, window, cx| {
                if *checked {
                    confirm_enable_dns_override(window, cx);
                } else {
                    models::update_settings(cx, Timing::Immediate, |s| s.dns.enable_override = false);
                }
            })
    });
    anim.group(
        SettingPage::new(t!("settings.dns.title").into_owned()).icon(Icon::from(Lucide::Network)),
        0,
        SettingGroup::new().items([
            SettingItem::new(t!("settings.dns.override").into_owned(), toggle)
                .description(t!("settings.dns.override_desc").into_owned()),
            SettingItem::new(t!("settings.dns.config").into_owned(), edit_button("edit-dns", dns_dialog::open))
                .description(dns_summary(&config)),
        ]),
        cx,
    )
}

fn confirm_enable_dns_override(window: &mut Window, cx: &mut App) {
    let has_profile_dns =
        app::models(cx).runtime.read(cx).get().as_deref().is_some_and(|r| r.exists_keys.contains("dns"));
    let description = if has_profile_dns { t!("dns.confirm_profile_desc") } else { t!("dns.confirm_desc") };
    window.open_alert_dialog(cx, move |dialog, _, _| {
        dialog
            .title(t!("dns.confirm_title").into_owned())
            .description(description.clone().into_owned())
            .show_cancel(true)
            .cancel_text(t!("dns.confirm_cancel").into_owned())
            .ok_text(t!("dns.confirm_ok").into_owned())
            .on_ok(|_, _, cx| {
                models::update_settings(cx, Timing::Immediate, |s| s.dns.enable_override = true);
                true
            })
    });
}

/// 描述里显示模式和前几个 nameserver
fn dns_summary(config: &DnsConfig) -> String {
    const SHOWN: usize = 2;
    let mut parts = Vec::new();
    if let Some(mode) = config.dns.get("enhanced-mode").and_then(Value::as_str) {
        parts.push(mode.to_owned());
    }
    if let Some(servers) = config.dns.get("nameserver").and_then(Value::as_sequence) {
        let mut shown: Vec<&str> = servers.iter().filter_map(Value::as_str).take(SHOWN).collect();
        if servers.len() > SHOWN {
            shown.push("…");
        }
        if !shown.is_empty() {
            parts.push(shown.join(", "));
        }
    }
    if parts.is_empty() { t!("settings.dns.config_empty").into_owned() } else { parts.join(" · ") }
}

fn tray_page(anim: PageAnim, cx: &App) -> SettingPage {
    anim.group(
        SettingPage::new(t!("settings.tray.title").into_owned()).icon(Icon::from(Lucide::Menu)),
        0,
        SettingGroup::new().items([
            SettingItem::new(
                t!("settings.tray.click_action").into_owned(),
                choice(CLICK_ACTIONS, |s| s.tray.click_action, |s, v| s.tray.click_action = v),
            ),
            SettingItem::new(
                t!("settings.tray.proxy_groups").into_owned(),
                choice(TRAY_GROUPS, |s| s.tray.proxy_groups, |s, v| s.tray.proxy_groups = v),
            ),
        ]),
        cx,
    )
}

fn hotkeys_page(anim: PageAnim, cx: &App) -> SettingPage {
    let hotkeys = cx.global::<Hotkeys>();
    let unavailable = hotkeys.unavailable();
    let global_desc = match unavailable {
        None => t!("settings.hotkeys.enable_global_desc"),
        Some(Unavailable::Wayland) => t!("settings.hotkeys.wayland_desc"),
        Some(Unavailable::Failed(e)) => t!("settings.hotkeys.unavailable_desc", error = e),
    };
    let wayland = matches!(unavailable, Some(Unavailable::Wayland));
    let launcher = &cx.global::<app::AppGlobal>().install.launcher;
    let enable_global = SettingField::switch(
        |cx| models::settings(cx).hotkeys.enable_global && cx.global::<Hotkeys>().unavailable().is_none(),
        |value, cx| models::update_settings(cx, Timing::Immediate, move |s| s.hotkeys.enable_global = value),
    )
    .cursor_pointer();
    let notify = SettingField::switch(
        |cx| models::settings(cx).hotkeys.notify,
        |value, cx| models::update_settings(cx, Timing::Immediate, move |s| s.hotkeys.notify = value),
    )
    .cursor_pointer();
    // Wayland 下在说明里给出命令，方便在桌面环境中绑定
    let actions = hotkeys::ACTIONS.iter().enumerate().map(|(ix, &(command, key))| {
        let item = SettingItem::new(t!(key).into_owned(), binding_field(ix, command, wayland));
        match hotkeys.problem(command) {
            Some(problem) => item.description(problem.message()),
            None if wayland => item.description(hotkeys::action_command(launcher, command)),
            None => item,
        }
    });
    anim.groups(
        SettingPage::new(t!("settings.hotkeys.title").into_owned()).icon(Icon::from(Lucide::Keyboard)),
        [
            SettingGroup::new().items([
                SettingItem::new(t!("settings.hotkeys.enable_global").into_owned(), enable_global)
                    .description(global_desc.into_owned())
                    .disabled(unavailable.is_some()),
                SettingItem::new(t!("settings.hotkeys.notify").into_owned(), notify)
                    .description(t!("settings.hotkeys.notify_desc").into_owned()),
            ]),
            SettingGroup::new().title(t!("settings.hotkeys.group_actions").into_owned()).items(actions),
        ],
        cx,
    )
}

/// 绑定的按键和录入按钮；已绑定时可以清除，Wayland 下可以复制命令
fn binding_field(ix: usize, command: Command, wayland: bool) -> SettingField<SharedString> {
    SettingField::render(move |options, _, cx| {
        let recording = cx.global::<Hotkeys>().recording() == Some(command);
        let binding = models::settings(cx).hotkeys.bindings.get(command.name()).cloned();
        let disabled = options.is_disabled();
        let current = if recording {
            div().text_sm().text_color(cx.theme().primary).child(SharedString::from(t!("settings.hotkeys.recording")))
        } else if let Some(binding) = &binding {
            div().child(Kbd::label(binding.clone()).outline())
        } else {
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(t!("settings.hotkeys.not_set")))
        };
        let record = Button::new(("hotkey-record", ix))
            .small()
            .outline()
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer());
        let record = if recording {
            record.label(SharedString::from(t!("common.cancel"))).on_click(|_, _, cx| hotkeys::stop_recording(cx))
        } else {
            let label = if binding.is_some() { t!("settings.hotkeys.change") } else { t!("settings.hotkeys.set") };
            record.label(SharedString::from(label)).on_click(move |_, _, cx| hotkeys::start_recording(command, cx))
        };
        let clear = (binding.is_some() && !recording).then(|| {
            Button::new(("hotkey-clear", ix))
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::Close))
                .tooltip(SharedString::from(t!("settings.hotkeys.clear")))
                .disabled(disabled)
                .when(!disabled, |this| this.cursor_pointer())
                .on_click(move |_, _, cx| {
                    models::update_settings(cx, Timing::Immediate, move |s| {
                        s.hotkeys.bindings.remove(command.name());
                    });
                })
        });
        let copy = wayland.then(|| {
            Button::new(("hotkey-copy", ix))
                .xsmall()
                .ghost()
                .cursor_pointer()
                .icon(Icon::from(Lucide::Copy))
                .tooltip(SharedString::from(t!("settings.hotkeys.copy_command")))
                .on_click(move |_, _, cx| {
                    let launcher = &cx.global::<app::AppGlobal>().install.launcher;
                    cx.write_to_clipboard(ClipboardItem::new_string(hotkeys::action_command(launcher, command)));
                    notify::success(t!("settings.hotkeys.command_copied"), cx);
                })
        });
        h_flex().gap_2().child(current).child(record).children(clear).children(copy)
    })
}

fn appearance_page(page: &SettingsPage, anim: PageAnim, cx: &App) -> SettingPage {
    let mut columns = vec![(SharedString::from("0"), SharedString::from(t!("settings.appearance.proxy_columns_auto")))];
    columns.extend(
        (1..=super::proxies::MAX_COLUMNS)
            .map(|n| (SharedString::from(n.to_string()), SharedString::from(n.to_string()))),
    );
    let proxy_columns = SettingField::dropdown(
        columns,
        |cx| models::settings(cx).ui.proxy_columns.to_string().into(),
        |value, cx| {
            if let Ok(columns) = value.parse::<u8>() {
                models::update_settings(cx, Timing::Immediate, move |s| s.ui.proxy_columns = columns);
            }
        },
    )
    .cursor_pointer();
    let mut sizes = vec![(SharedString::from("0"), SharedString::from(t!("settings.appearance.font_default")))];
    sizes.extend(theme::FONT_SIZES.map(|n| (SharedString::from(n.to_string()), SharedString::from(n.to_string()))));
    let font_size = SettingField::dropdown(
        sizes,
        |cx| theme::Overrides::of(&models::settings(cx).general).font_size.unwrap_or(0).to_string().into(),
        |value, cx| {
            if let Ok(size) = value.parse::<u8>() {
                models::update_settings(cx, Timing::Immediate, move |s| {
                    s.general.font_size = (size > 0).then_some(size)
                });
            }
        },
    )
    .cursor_pointer();
    let mut themes_desc = t!("settings.appearance.themes_dir_desc").into_owned();
    let failed: Vec<_> = ThemeRegistry::global(cx)
        .failed_files()
        .iter()
        .filter_map(|f| f.path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    if !failed.is_empty() {
        themes_desc.push('\n');
        themes_desc.push_str(&t!("settings.appearance.themes_failed", files = failed.join(", ")));
    }
    anim.groups(
        SettingPage::new(t!("settings.appearance.title").into_owned()).icon(Icon::from(Lucide::Palette)),
        [
            SettingGroup::new().items([
                SettingItem::new(
                    t!("settings.general.theme").into_owned(),
                    choice(THEMES, |s| s.general.theme, |s, v| s.general.theme = v),
                ),
                SettingItem::new(
                    t!("settings.appearance.light_theme").into_owned(),
                    theme_choice(ThemeMode::Light, cx),
                ),
                SettingItem::new(t!("settings.appearance.dark_theme").into_owned(), theme_choice(ThemeMode::Dark, cx)),
                SettingItem::new(t!("settings.appearance.accent").into_owned(), accent_field(&page.accent))
                    .description(t!("settings.appearance.accent_desc").into_owned()),
                SettingItem::new(
                    t!("settings.appearance.themes_dir").into_owned(),
                    button_field("themes-dir", Lucide::FileUp, "settings.appearance.open_themes_dir", |_, cx| {
                        open_dir(&app::core(cx).paths().themes_dir(), cx)
                    }),
                )
                .description(themes_desc),
            ]),
            SettingGroup::new().items([
                SettingItem::new(t!("settings.appearance.font").into_owned(), font_field(&page.ui_font)),
                SettingItem::new(t!("settings.appearance.font_size").into_owned(), font_size)
                    .description(t!("settings.appearance.font_size_desc").into_owned()),
                SettingItem::new(t!("settings.appearance.mono_font").into_owned(), font_field(&page.mono_font))
                    .description(t!("settings.appearance.mono_font_desc").into_owned()),
            ]),
            SettingGroup::new().items([
                SettingItem::new(t!("settings.appearance.proxy_columns").into_owned(), proxy_columns),
                SettingItem::new(
                    t!("settings.appearance.group_icons").into_owned(),
                    switch(|s| s.ui.group_icons, |s, v| s.ui.group_icons = v),
                )
                .description(t!("settings.appearance.group_icons_desc").into_owned()),
                SettingItem::new(
                    t!("settings.appearance.traffic_graph").into_owned(),
                    switch(|s| s.ui.traffic_graph, |s, v| s.ui.traffic_graph = v),
                )
                .description(t!("settings.appearance.traffic_graph_desc").into_owned()),
                SettingItem::new(
                    t!("settings.appearance.show_memory").into_owned(),
                    switch(|s| s.ui.show_memory, |s, v| s.ui.show_memory = v),
                )
                .description(t!("settings.appearance.show_memory_desc").into_owned()),
            ]),
        ],
        cx,
    )
}

/// 浅色或深色模式用的主题，选项是主题目录里加载到的主题加上内置的
fn theme_choice(mode: ThemeMode, cx: &App) -> SettingField<SharedString> {
    fn slot(general: &mut GeneralSettings, mode: ThemeMode) -> &mut Option<String> {
        if mode.is_dark() { &mut general.dark_theme } else { &mut general.light_theme }
    }
    let registry = ThemeRegistry::global(cx);
    let builtin = theme::selected(registry, None, mode).name.clone();
    let items = theme::choices(registry, mode)
        .iter()
        .map(|t| {
            let label = if t.name == builtin {
                SharedString::from(t!("settings.appearance.theme_builtin"))
            } else {
                t.name.clone()
            };
            (t.name.clone(), label)
        })
        .collect();
    SettingField::dropdown(
        items,
        move |cx| {
            let mut general = models::settings(cx).general.clone();
            theme::selected(ThemeRegistry::global(cx), slot(&mut general, mode).as_deref(), mode).name.clone()
        },
        move |name, cx| {
            let name = name.to_string();
            models::update_settings(cx, Timing::Immediate, move |s| *slot(&mut s.general, mode) = Some(name.clone()));
        },
    )
    .cursor_pointer()
}

/// 取色器和“恢复主题的颜色”
fn accent_field(state: &Entity<ColorPickerState>) -> SettingField<SharedString> {
    let state = state.clone();
    SettingField::render(move |options, _, cx| {
        let custom = models::settings(cx).general.accent_color.is_some();
        let disabled = !custom || options.is_disabled();
        h_flex()
            .gap_2()
            .child(
                ColorSelect::new(&state)
                    .small()
                    .w_32()
                    .cursor_pointer()
                    .featured_colors(featured_accents())
                    .placeholder(SharedString::from(t!("settings.appearance.accent_theme"))),
            )
            .child(
                Button::new("accent-reset")
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::RotateCcw))
                    .tooltip(SharedString::from(t!("settings.appearance.accent_reset")))
                    .disabled(disabled)
                    .when(!disabled, |this| this.cursor_pointer())
                    .on_click(|_, _, cx| {
                        models::update_settings(cx, Timing::Immediate, |s| s.general.accent_color = None)
                    }),
            )
    })
}

fn featured_accents() -> Vec<Hsla> {
    use gpui_kit::component::{
        amber_500, blue_600, cyan_600, emerald_600, indigo_600, orange_500, rose_600, sky_500, teal_600, violet_600,
    };
    vec![
        theme::default_accent(),
        rose_600(),
        blue_600(),
        sky_500(),
        indigo_600(),
        violet_600(),
        orange_500(),
        amber_500(),
        emerald_600(),
        teal_600(),
        cyan_600(),
    ]
}

fn font_select(fonts: &[SharedString], chosen: Option<&str>, window: &mut Window, cx: &mut App) -> Entity<FontSelect> {
    let selected = chosen.and_then(|chosen| fonts.iter().position(|f| f == chosen)).map(IndexPath::new);
    cx.new(|cx| SelectState::new(SearchableVec::new(fonts.to_vec()), selected, window, cx).searchable(true))
}

/// 选了字体，或者清除了改用主题的或系统的
fn set_font(
    event: &SelectEvent<SearchableVec<SharedString>>,
    slot: fn(&mut AppSettings) -> &mut Option<String>,
    cx: &mut App,
) {
    let SelectEvent::Confirm(name) = event;
    let name = name.as_ref().map(ToString::to_string);
    models::update_settings(cx, Timing::Immediate, move |s| *slot(s) = name.clone());
}

fn font_field(state: &Entity<FontSelect>) -> SettingField<SharedString> {
    let state = state.clone();
    SettingField::render(move |options, _, _| {
        let disabled = options.is_disabled();
        Select::new(&state)
            .small()
            .w_56()
            .cleanable(true)
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .placeholder(SharedString::from(t!("settings.appearance.font_default")))
            .search_placeholder(SharedString::from(t!("settings.appearance.font_search")))
    })
}

fn advanced_page(anim: PageAnim, cx: &App) -> SettingPage {
    let settings = models::settings(cx);
    let core = app::core(cx);
    let paths = core.paths();
    let test_url = SettingField::input(
        |cx| models::settings(cx).latency.test_url.clone().into(),
        |value, cx| {
            let url = value.trim().to_owned();
            models::update_settings_text(cx, move |s| s.latency.test_url = url.clone());
        },
    );
    let timeout = SettingField::number_input(
        NumberFieldOptions { min: 100.0, max: 60_000.0, step: 500.0 },
        |cx| f64::from(models::settings(cx).latency.timeout_ms),
        |value, cx| {
            let ms = value as u32;
            models::update_settings_text(cx, move |s| s.latency.timeout_ms = ms);
        },
    );
    let concurrency = SettingField::number_input(
        NumberFieldOptions { min: 1.0, max: 64.0, step: 1.0 },
        |cx| f64::from(models::settings(cx).latency.concurrency),
        |value, cx| {
            let n = value as u32;
            models::update_settings_text(cx, move |s| s.latency.concurrency = n);
        },
    );
    let interval = SettingField::number_input(
        NumberFieldOptions { min: 1.0, max: 1440.0, step: 5.0 },
        |cx| f64::from(models::settings(cx).latency.auto_detect_interval),
        |value, cx| {
            let minutes = value as u32;
            models::update_settings_text(cx, move |s| s.latency.auto_detect_interval = minutes);
        },
    );
    let log_level = SettingField::dropdown(
        APP_LOG_LEVELS.iter().map(|l| (SharedString::from(l.as_str()), SharedString::from(l.as_str()))).collect(),
        |cx| models::settings(cx).logging.level.as_str().into(),
        |value, cx| {
            if let Some(level) = APP_LOG_LEVELS.into_iter().find(|l| l.as_str() == value.as_ref()) {
                models::update_settings(cx, Timing::Immediate, move |s| s.logging.level = level);
            }
        },
    )
    .cursor_pointer();
    anim.groups(
        SettingPage::new(t!("settings.advanced.title").into_owned()).icon(Icon::from(Lucide::Wrench)),
        [
            SettingGroup::new().title(t!("settings.advanced.group_latency").into_owned()).items([
                SettingItem::new(t!("settings.advanced.test_url").into_owned(), test_url),
                SettingItem::new(t!("settings.advanced.timeout").into_owned(), timeout),
                SettingItem::new(t!("settings.advanced.concurrency").into_owned(), concurrency)
                    .description(t!("settings.advanced.concurrency_desc").into_owned()),
                SettingItem::new(
                    t!("settings.advanced.auto_detect").into_owned(),
                    switch(|s| s.latency.auto_detect, |s, v| s.latency.auto_detect = v),
                )
                .description(t!("settings.advanced.auto_detect_desc").into_owned()),
                SettingItem::new(t!("settings.advanced.auto_detect_interval").into_owned(), interval)
                    .disabled(!settings.latency.auto_detect),
            ]),
            SettingGroup::new().title(t!("settings.advanced.group_behavior").into_owned()).items([
                SettingItem::new(
                    t!("settings.advanced.close_connections").into_owned(),
                    switch(
                        |s| s.behavior.close_connections_on_switch,
                        |s, v| s.behavior.close_connections_on_switch = v,
                    ),
                )
                .description(t!("settings.advanced.close_connections_desc").into_owned()),
                SettingItem::new(
                    t!("settings.advanced.builtin_enhance").into_owned(),
                    switch(|s| s.behavior.builtin_enhance, |s, v| s.behavior.builtin_enhance = v),
                )
                .description(t!("settings.advanced.builtin_enhance_desc").into_owned()),
            ]),
            SettingGroup::new().title(t!("settings.advanced.group_app").into_owned()).items([
                SettingItem::new(t!("settings.advanced.log_level").into_owned(), log_level),
                SettingItem::new(
                    t!("settings.advanced.data_dir").into_owned(),
                    dir_field("data-dir", paths.data_dir().into()),
                ),
                SettingItem::new(
                    t!("settings.advanced.logs_dir").into_owned(),
                    dir_field("logs-dir", paths.logs_dir()),
                ),
                SettingItem::new(
                    t!("settings.advanced.diagnostics").into_owned(),
                    button_field(
                        "export-diagnostics",
                        Lucide::FileArchive,
                        "settings.advanced.diagnostics_button",
                        app::diagnostics::export,
                    ),
                )
                .description(t!("settings.advanced.diagnostics_desc").into_owned()),
                SettingItem::new(
                    t!("settings.advanced.reload").into_owned(),
                    button_field("reload-settings", Lucide::RotateCw, "settings.advanced.reload_button", |_, cx| {
                        app::run(Command::ReloadConfig, cx)
                    }),
                )
                .description(t!("settings.advanced.reload_desc").into_owned()),
                SettingItem::new(
                    t!("settings.advanced.import_cvr").into_owned(),
                    button_field(
                        "import-cvr",
                        Lucide::ArrowDownToLine,
                        "settings.advanced.import_cvr_button",
                        app::cvr_import::choose,
                    ),
                )
                .description(t!("settings.advanced.import_cvr_desc").into_owned()),
                SettingItem::new(
                    t!("settings.advanced.reset").into_owned(),
                    button_field("reset-settings", Lucide::RotateCcw, "settings.advanced.reset_button", confirm_reset),
                )
                .description(t!("settings.advanced.reset_desc").into_owned()),
            ]),
        ],
        cx,
    )
}

fn confirm_reset(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |dialog, _, _| {
        dialog
            .title(t!("settings.advanced.reset_title").into_owned())
            .description(t!("settings.advanced.reset_desc").into_owned())
            .show_cancel(true)
            .ok_text(t!("settings.advanced.reset_button").into_owned())
            .ok_variant(ButtonVariant::Danger)
            .on_ok(|_, _, cx| {
                models::update_settings(cx, Timing::Immediate, |s| {
                    *s = AppSettings::default();
                });
                true
            })
    });
}

fn about_page(anim: PageAnim, cx: &App) -> SettingPage {
    let core_version = app::models(cx).run.read(cx).get().core_version.clone().unwrap_or_else(|| "—".to_owned());
    let source = SettingField::render(|options, _, _| {
        let disabled = options.is_disabled();
        Button::new("open-source")
            .small()
            .outline()
            .icon(Icon::from(Lucide::ExternalLink))
            .label(SharedString::from(t!("common.open")))
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(|_, _, cx| cx.open_url(env!("CARGO_PKG_REPOSITORY")))
    });
    let geo_source = SettingField::render(|options, _, _| {
        let disabled = options.is_disabled();
        Button::new("open-geo-source")
            .small()
            .outline()
            .icon(Icon::from(Lucide::ExternalLink))
            .label(SharedString::from(t!("common.open")))
            .disabled(disabled)
            .when(!disabled, |this| this.cursor_pointer())
            .on_click(|_, _, cx| cx.open_url(cm_core::geo::PROJECT_URL))
    });
    anim.group(
        SettingPage::new(t!("settings.about.title").into_owned()).icon(Icon::from(Lucide::Info)),
        0,
        SettingGroup::new().items([
            version_item(cx),
            SettingItem::new(t!("settings.core.version").into_owned(), text_field(core_version)),
            SettingItem::new("GPUI Kit", text_field(env!("GPUI_KIT_VERSION").into())),
            SettingItem::new(t!("settings.about.license").into_owned(), text_field("GPL-3.0-only".into()))
                .description(t!("settings.about.license_desc").into_owned()),
            SettingItem::new(
                t!("settings.about.third_party").into_owned(),
                button_field("third-party-licenses", Lucide::Scale, "common.view", view_third_party_licenses),
            )
            .description(t!("settings.about.third_party_desc").into_owned()),
            SettingItem::new(t!("settings.about.source").into_owned(), source)
                .description(env!("CARGO_PKG_REPOSITORY")),
            SettingItem::new(t!("settings.about.geo").into_owned(), geo_source)
                .description(t!("settings.about.geo_desc", url = cm_core::geo::PROJECT_URL).into_owned()),
        ]),
        cx,
    )
}

/// 本应用的版本、检查结果、后台下载进度和检查更新按钮
fn version_item(cx: &App) -> SettingItem {
    let app_update = app::models(cx).app_update.read(cx);
    let current = current_app_update(cx);
    let description = match app_update.progress() {
        AppUpdateProgress::Checking => t!("settings.about.update_checking"),
        AppUpdateProgress::Downloading { version, received, total } => {
            let progress = match total {
                Some(total) => format!("{} / {}", fmt::bytes(*received), fmt::bytes(*total)),
                None => fmt::bytes(*received),
            };
            t!("settings.about.update_downloading", version = version, progress = progress)
        }
        AppUpdateProgress::Verifying { version } => t!("settings.about.update_verifying", version = version),
        AppUpdateProgress::Idle => match current {
            Some(u) if u.available() && app_update.downloaded_for(&u.latest).is_some() => {
                t!("settings.about.update_ready", version = u.latest)
            }
            Some(u) if u.available() => t!("settings.about.update_available", version = u.latest),
            Some(_) => t!("update.up_to_date"),
            None => t!("settings.about.update_desc"),
        },
    };
    let field = SettingField::render(|_, _, cx| {
        let model = app::models(cx).app_update.clone();
        let app_update = model.read(cx);
        let available = current_app_update(cx).filter(|u| u.available()).cloned();
        let version_label = div().text_sm().text_color(cx.theme().muted_foreground).child(env!("CARGO_PKG_VERSION"));

        match app_update.progress() {
            AppUpdateProgress::Downloading { received, total, .. } => {
                let percent = total.filter(|t| *t > 0).map_or(0.0, |t| *received as f32 / t as f32 * 100.0);
                return h_flex()
                    .gap_2()
                    .child(version_label)
                    .child(spinner().xsmall())
                    .child(div().w_32().child(Progress::new("app-update-progress").xsmall().value(percent)))
                    .when_some(available, |this, update| {
                        this.child(
                            Button::new("view-app-update-downloading")
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .label(SharedString::from(t!("settings.about.update_view")))
                                .on_click(move |_, _, cx| app::update::show(update.clone(), cx)),
                        )
                    })
                    .child(
                        Button::new("cancel-app-update-download")
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Close))
                            .tooltip(SharedString::from(t!("common.cancel")))
                            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.cancel(cx))),
                    )
                    .into_any_element();
            }
            AppUpdateProgress::Verifying { .. } => {
                return h_flex()
                    .gap_2()
                    .child(version_label)
                    .child(spinner().xsmall())
                    .child(
                        Button::new("cancel-app-update-verify")
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Close))
                            .tooltip(SharedString::from(t!("common.cancel")))
                            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.cancel(cx))),
                    )
                    .into_any_element();
            }
            _ => {}
        }

        let checking = app_update.checking();
        let ready_version =
            available.as_ref().filter(|u| app_update.downloaded_for(&u.latest).is_some()).map(|u| u.latest.clone());

        if let (Some(update), Some(version)) = (available.clone(), ready_version) {
            return h_flex()
                .gap_2()
                .child(version_label)
                .child(
                    Button::new("view-app-update-ready")
                        .small()
                        .ghost()
                        .cursor_pointer()
                        .label(SharedString::from(t!("settings.about.update_view")))
                        .on_click(move |_, _, cx| app::update::show(update.clone(), cx)),
                )
                .child(
                    Button::new("open-app-update-ready")
                        .small()
                        .primary()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Download))
                        .label(SharedString::from(t!("settings.about.update_open")))
                        .on_click(move |_, _, cx| app::update::open_downloaded(&version, cx)),
                )
                .into_any_element();
        }

        let button = if available.is_some() {
            Button::new("view-app-update")
                .primary()
                .icon(Icon::from(Lucide::Download))
                .label(SharedString::from(t!("settings.about.update_view")))
        } else {
            Button::new("check-app-update")
                .icon(Icon::from(Lucide::RefreshCw))
                .loading_icon(Icon::from(Lucide::RefreshCw))
                .label(SharedString::from(t!("settings.about.update_check")))
        };
        h_flex()
            .gap_3()
            .child(version_label)
            .child(
                button
                    .small()
                    .loading(checking)
                    .disabled(checking)
                    .when(!checking, |this| this.cursor_pointer())
                    .on_click(move |_, _, cx| match available.clone() {
                        Some(update) => app::update::show(update, cx),
                        None => model.update(cx, |model, cx| model.check(cx)),
                    }),
            )
            .into_any_element()
    });
    SettingItem::new(t!("settings.about.version").into_owned(), field).description(description.into_owned())
}

/// 最近一次检查的结果；之后切换了渠道就作废
fn current_app_update(cx: &App) -> Option<&AppUpdate> {
    let channel = updater::effective_channel(models::settings(cx).general.update_channel);
    app::models(cx).app_update.read(cx).latest().filter(|u| u.channel == channel)
}

/// 由 `cargo xtask licenses` 生成
fn view_third_party_licenses(window: &mut Window, cx: &mut App) {
    const LICENSES: &str = include_str!("../../../../assets/THIRD-PARTY-LICENSES.txt");
    TextDialog::new(t!("settings.about.third_party"), LICENSES.to_owned()).large().readonly().open(window, cx);
}

/// 应用设置里的开关
fn switch(get: fn(&AppSettings) -> bool, set: fn(&mut AppSettings, bool)) -> SettingField<bool> {
    SettingField::switch(
        move |cx| get(&models::settings(cx)),
        move |value, cx| models::update_settings(cx, Timing::Immediate, move |s| set(s, value)),
    )
    .cursor_pointer()
}

/// 应用设置里的枚举，下拉框的值是选项的翻译键
fn choice<T>(
    options: &'static [(T, &'static str)],
    get: fn(&AppSettings) -> T,
    set: fn(&mut AppSettings, T),
) -> SettingField<SharedString>
where
    T: Copy + PartialEq + Send + Sync + 'static,
{
    choice_by(options, |key| t!(key).into(), get, set)
}

/// 同上，`label` 把选项的键转成显示的文字
fn choice_by<T>(
    options: &'static [(T, &'static str)],
    label: fn(&'static str) -> SharedString,
    get: fn(&AppSettings) -> T,
    set: fn(&mut AppSettings, T),
) -> SettingField<SharedString>
where
    T: Copy + PartialEq + Send + Sync + 'static,
{
    let items = options.iter().map(|(_, key)| (SharedString::from(*key), label(key))).collect();
    SettingField::dropdown(
        items,
        move |cx| {
            let value = get(&models::settings(cx));
            options.iter().find(|(o, _)| *o == value).map(|(_, key)| SharedString::from(*key)).unwrap_or_default()
        },
        move |key, cx| {
            if let Some(&(value, _)) = options.iter().find(|(_, k)| *k == key.as_ref()) {
                models::update_settings(cx, Timing::Immediate, move |s| set(s, value));
            }
        },
    )
    .cursor_pointer()
}

/// clash-base 里的布尔项
fn base_switch(key: &'static str) -> SettingField<bool> {
    SettingField::switch(
        move |cx| base_bool(&models::base(cx), key),
        move |value, cx| {
            models::update_base(cx, Timing::Immediate, move |b: &mut ClashBase| {
                b.0.insert(key.into(), value.into());
            });
        },
    )
    .cursor_pointer()
}

fn base_bool(base: &ClashBase, key: &str) -> bool {
    base.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn base_str<'a>(base: &'a ClashBase, key: &str) -> Option<&'a str> {
    base.get(key).and_then(|v| v.as_str())
}

/// 只读的文字
fn text_field(text: String) -> SettingField<SharedString> {
    let text = SharedString::from(text);
    SettingField::render(move |_, _, cx| div().text_sm().text_color(cx.theme().muted_foreground).child(text.clone()))
}

/// 目录路径和打开按钮
fn dir_field(id: &'static str, dir: PathBuf) -> SettingField<SharedString> {
    let label = SharedString::from(dir.display().to_string());
    SettingField::render(move |_, _, cx| {
        let dir = dir.clone();
        h_flex()
            .gap_2()
            .max_w_96()
            .child(div().min_w_0().truncate().text_sm().text_color(cx.theme().muted_foreground).child(label.clone()))
            .child(
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::FileUp))
                    .tooltip(SharedString::from(t!("common.open")))
                    .on_click(move |_, _, cx| open_dir(&dir, cx)),
            )
    })
}

fn open_dir(dir: &std::path::Path, cx: &mut App) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        notify::warning(format!("{}: {e}", dir.display()), cx);
        return;
    }
    cx.open_with_system(dir);
}

fn set_core_running(running: bool, cx: &mut App) {
    let core = app::core(cx);
    let task = if running { core.start_core() } else { core.stop_core() };
    cx.spawn(async move |cx| {
        if let Err(e) = task.await {
            cx.update(|cx| notify::core_error(&e, cx));
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_ui_templates() {
        let template = "https://example.com/board/#/setup?hostname=%host&port=%port&secret=%secret";
        assert_eq!(web_ui_name(template), "example.com/board");
        assert_eq!(web_ui_name("https://example.com/?x=1"), "example.com");
        assert_eq!(web_ui_name("not a url"), "not a url");
        assert_eq!(web_ui_origin(template).as_deref(), Some("https://example.com"));
        assert_eq!(web_ui_origin("http://127.0.0.1:8080/ui").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(web_ui_origin("file:///tmp/ui.html"), None);

        let mut ec = ExternalController { listen: "0.0.0.0:9090".into(), secret: "a b&c".into(), ..Default::default() };
        assert_eq!(
            web_ui_url(template, &ec).unwrap(),
            "https://example.com/board/#/setup?hostname=127.0.0.1&port=9090&secret=a+b%26c"
        );
        ec.listen = "192.168.1.2:9097".into();
        ec.secret.clear();
        assert!(web_ui_url(template, &ec).unwrap().ends_with("hostname=192.168.1.2&port=9097&secret="));
        ec.listen = "bad".into();
        assert_eq!(web_ui_url(template, &ec), None);
    }

    #[test]
    fn splits_lines() {
        assert_eq!(lines(" a \n\nb\na\n"), ["a", "b"]);
        assert!(lines("\n  \n").is_empty());
    }

    #[test]
    fn tun_values() {
        assert!(valid_device(""));
        assert!(valid_device("Meta-0.tun_1"));
        assert!(!valid_device("tun 0"));
        assert!(!valid_device("a-very-long-name"));

        for ok in ["any:53", "tcp://any:53", "udp://198.18.0.2:53", "0.0.0.0:5353", "[::]:53"] {
            assert!(valid_hijack(ok), "{ok}");
        }
        for bad in ["any", "any:0", "dns://any:53", "example.com:53", "1.2.3.4:65536", "::1:53"] {
            assert!(!valid_hijack(bad), "{bad}");
        }

        assert_eq!(parse_cidr("192.168.0.0/16").as_deref(), Some("192.168.0.0/16"));
        assert_eq!(parse_cidr("10.0.0.1").as_deref(), Some("10.0.0.1/32"));
        assert_eq!(parse_cidr("fd00:0::1").as_deref(), Some("fd00::1/128"));
        assert_eq!(parse_cidr("fd7a:115c:a1e0::/48").as_deref(), Some("fd7a:115c:a1e0::/48"));
        for bad in ["10.0.0.0/33", "::/129", "10.0.0.0/+8", "10.0.0.0/", "10.0.0/8", "localhost"] {
            assert_eq!(parse_cidr(bad), None, "{bad}");
        }
        assert_eq!(cidr_list("10.0.0.1\n10.0.0.1/32\nbad\n172.17.0.0/16\n"), ["10.0.0.1/32", "172.17.0.0/16"]);
    }

    #[test]
    fn tun_edits() {
        let mut base = ClashBase::default();
        tun_edit("device", Some("Meta".into()))(&mut base);
        assert_eq!(tun_value(&base, "device").and_then(Value::as_str), Some("Meta"));
        tun_edit("device", None)(&mut base);
        assert_eq!(tun_value(&base, "device"), None);
        tun_edit("dns-hijack", Some(Value::Sequence(Vec::new())))(&mut base);
        assert!(tun_list(&base, "dns-hijack").is_empty());
        assert!(tun_value(&base, "dns-hijack").is_some());
        assert_eq!(tun_list(&ClashBase::default(), "dns-hijack"), ["any:53", "tcp://any:53"]);
        assert_eq!(tun_value(&ClashBase::default(), "dns-mode").and_then(Value::as_str), Some("hijack"));

        // tun 不是 Mapping 时换成新的
        base.0.insert("tun".into(), Value::Null);
        tun_edit("mtu", Some(1400u32.into()))(&mut base);
        assert_eq!(tun_value(&base, "mtu").and_then(Value::as_u64), Some(1400));
    }
}
