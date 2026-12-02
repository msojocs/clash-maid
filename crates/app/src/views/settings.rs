//! 设置页（docs/06-ui.md §4.8）。
//!
//! 设置组件按位置保存输入框的状态，所以每组的条目固定不变，不可用的条目用 `disabled` 表示。

use std::path::PathBuf;

use cg_config::enhance::DnsOverrideState;
use cg_config::settings::{CloseBehavior, CoreChannel, DEFAULT_PAC, LogLevel, Theme, TrayClickAction, TrayProxyGroups};
use cg_config::{AppSettings, ClashBase, DnsConfig};
use cg_core::core::manager::CoreState;
use cg_core::core::upgrade::{CoreUpdate, UpgradeProgress};
use cg_core::settings::Timing;
use cg_core::sysproxy::PORT_PLACEHOLDER;
use cg_platform::sysproxy::split_bypass;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::setting::{
    NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex};
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, Window, div,
};
use rust_i18n::t;
use serde_yaml_ng::Value;

use super::dns_dialog;
use super::text_dialog::TextDialog;
use crate::app::{self, notify};
use crate::command::Command;
use crate::{fmt, i18n, models};

const THEMES: &[(Theme, &str)] = &[
    (Theme::System, "settings.general.theme_system"),
    (Theme::Light, "settings.general.theme_light"),
    (Theme::Dark, "settings.general.theme_dark"),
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

pub struct SettingsPage {
    /// 正在更新 Geo 数据
    geo: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.settings, |_, _, cx| cx.notify()),
            cx.observe(&models.base, |_, _, cx| cx.notify()),
            cx.observe(&models.dns, |_, _, cx| cx.notify()),
            cx.observe(&models.runtime, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.sysproxy, |_, _, cx| cx.notify()),
            cx.observe(&models.upgrade, |_, _, cx| cx.notify()),
        ];
        Self { geo: None, _subscriptions: subscriptions }
    }

    fn update_geo(&mut self, cx: &mut Context<Self>) {
        if self.geo.is_some() {
            return;
        }
        let task = app::core(cx).call(|client| async move { client.update_geo().await });
        self.geo = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.geo = None;
                cx.notify();
                match result {
                    Ok(()) => notify::success(t!("settings.core.geo_updated"), cx),
                    Err(e) => notify::core_error(&e, cx),
                }
            });
        }));
        cx.notify();
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Settings::new("settings").pages([
            general_page(),
            sysproxy_page(cx),
            core_page(cx),
            dns_page(cx),
            tray_page(),
            latency_page(),
            about_page(cx),
        ])
    }
}

fn general_page() -> SettingPage {
    let mut languages = vec![(SharedString::default(), SharedString::from(t!("settings.general.language_system")))];
    languages.extend(i18n::LANGUAGES.iter().map(|(code, name)| (SharedString::from(*code), SharedString::from(*name))));
    let language = SettingField::dropdown(
        languages,
        |cx| models::settings(cx).general.language.clone().unwrap_or_default().into(),
        |value, cx| {
            let language = Some(value.to_string()).filter(|v| !v.is_empty());
            models::update_settings(cx, Timing::Immediate, move |s| s.general.language = language.clone());
        },
    );
    SettingPage::new(t!("settings.general.title").into_owned()).icon(Icon::from(Lucide::Settings2)).group(
        SettingGroup::new().items([
            SettingItem::new(t!("settings.general.language").into_owned(), language),
            SettingItem::new(
                t!("settings.general.theme").into_owned(),
                choice(THEMES, |s| s.general.theme, |s, v| s.general.theme = v),
            ),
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
        ]),
    )
}

fn sysproxy_page(cx: &App) -> SettingPage {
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
    let enable = SettingField::switch(|cx| models::settings(cx).system_proxy.enable, app::set_system_proxy);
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
    SettingPage::new(t!("settings.sysproxy.title").into_owned()).icon(Icon::from(Lucide::Globe)).groups([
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
                .description(bypass_summary(&sp.bypass))
                .disabled(sp.pac),
        ]),
        SettingGroup::new().title(t!("settings.sysproxy.group_guard").into_owned()).items([
            SettingItem::new(
                t!("settings.sysproxy.guard").into_owned(),
                switch(|s| s.system_proxy.guard, |s, v| s.system_proxy.guard = v),
            )
            .description(guard_desc.into_owned()),
            SettingItem::new(t!("settings.sysproxy.guard_interval").into_owned(), guard_interval).disabled(!sp.guard),
        ]),
    ])
}

/// 描述里列出前几项
fn bypass_summary(bypass: &[String]) -> String {
    const SHOWN: usize = 4;
    match bypass.len() {
        0 => t!("settings.sysproxy.bypass_empty").into_owned(),
        n if n <= SHOWN => bypass.join(", "),
        n => t!("settings.sysproxy.bypass_more", list = bypass[..SHOWN].join(", "), n = n - SHOWN).into_owned(),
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
    SettingField::render(move |options, _, _| {
        Button::new(id)
            .small()
            .outline()
            .icon(Icon::from(Lucide::SquarePen))
            .label(SharedString::from(t!("common.edit")))
            .disabled(options.is_disabled())
            .on_click(move |_, window, cx| open(window, cx))
    })
}

fn core_page(cx: &mut Context<SettingsPage>) -> SettingPage {
    let page = cx.entity().downgrade();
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
    );
    let mixed_port = SettingField::number_input(
        NumberFieldOptions { min: 1.0, max: 65535.0, step: 1.0 },
        |cx| f64::from(models::base(cx).port("mixed-port").unwrap_or(0)),
        |value, cx| {
            let port = value as u16;
            models::update_base_text(cx, move |b| {
                b.0.insert("mixed-port".into(), port.into());
            });
        },
    );
    let log_level = SettingField::dropdown(
        CORE_LOG_LEVELS.iter().map(|l| (SharedString::from(*l), SharedString::from(*l))).collect(),
        |cx| base_str(&models::base(cx), "log-level").unwrap_or("info").to_owned().into(),
        |value, cx| {
            let level = value.to_string();
            models::update_base(cx, Timing::Immediate, move |b| {
                b.0.insert("log-level".into(), level.as_str().into());
            });
        },
    );
    let tun = SettingField::switch(|cx| models::settings(cx).tun.enable, app::set_tun);
    let tun_desc = if run.tun_capable { t!("settings.core.tun_desc") } else { t!("core.tun_unavailable") };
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
            .label(SharedString::from(t!("settings.core.restart_button")))
            .loading(busy)
            .disabled(busy)
            .on_click(|_, _, cx| app::run(Command::RestartCore, cx))
    });
    let geo = SettingField::render(move |_, _, cx| {
        let running = app::models(cx).run.read(cx).get().core.is_running();
        let updating = page.upgrade().is_some_and(|p| p.read(cx).geo.is_some());
        let page = page.clone();
        Button::new("update-geo")
            .small()
            .icon(Icon::from(Lucide::Download))
            .label(SharedString::from(t!("settings.core.geo_update")))
            .loading(updating)
            .disabled(updating || !running)
            .on_click(move |_, _, cx| {
                let _ = page.update(cx, |this, cx| this.update_geo(cx));
            })
    });

    SettingPage::new(t!("settings.core.title").into_owned()).icon(Icon::from(Lucide::Cpu)).groups([
        SettingGroup::new().title(t!("settings.core.group_runtime").into_owned()).items([
            SettingItem::new(t!("settings.core.running").into_owned(), running)
                .description(running_desc)
                .disabled(busy),
            SettingItem::new(
                t!("settings.core.channel").into_owned(),
                choice(CORE_CHANNELS, |s| s.core.channel, |s, v| s.core.channel = v),
            )
            .description(t!("settings.core.channel_desc").into_owned()),
            version,
            upgrade_item(cx),
            SettingItem::new(t!("settings.core.restart").into_owned(), restart),
            SettingItem::new(t!("settings.core.geo").into_owned(), geo)
                .description(t!("settings.core.geo_desc").into_owned()),
            SettingItem::new(t!("settings.core.log_level").into_owned(), log_level),
        ]),
        SettingGroup::new().title(t!("settings.core.group_network").into_owned()).items([
            SettingItem::new(t!("settings.core.mixed_port").into_owned(), mixed_port),
            SettingItem::new(t!("settings.core.allow_lan").into_owned(), base_switch("allow-lan")),
            SettingItem::new(t!("settings.core.ipv6").into_owned(), base_switch("ipv6")),
            SettingItem::new(t!("settings.core.tun").into_owned(), tun)
                .description(tun_desc.into_owned())
                .disabled(!run.tun_capable && !models::settings(cx).tun.enable),
        ]),
    ])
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
                .child(div().w_32().child(Progress::new("core-upgrade-progress").xsmall().value(percent)))
                .child(
                    Button::new("cancel-core-upgrade")
                        .xsmall()
                        .ghost()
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
                .label(SharedString::from(t!("settings.core.upgrade_check")))
        };
        button
            .small()
            .loading(busy)
            .disabled(busy)
            .on_click(move |_, _, cx| {
                model.update(cx, |upgrade, cx| if available { upgrade.install(cx) } else { upgrade.check(cx) })
            })
            .into_any_element()
    });
    SettingItem::new(t!("settings.core.upgrade").into_owned(), field).description(description.into_owned())
}

/// 最近一次检查的结果；之后切换了渠道就作废
fn current_update(cx: &App) -> Option<&CoreUpdate> {
    let channel = models::settings(cx).core.channel;
    app::models(cx).upgrade.read(cx).update().filter(|u| u.channel == channel)
}

/// DNS 覆写（docs/04-config.md §7）
fn dns_page(cx: &App) -> SettingPage {
    let enabled = models::settings(cx).dns.enable_override;
    let config = app::models(cx).dns.read(cx).get().clone();
    let runtime = app::models(cx).runtime.read(cx).get().clone();
    let status = match runtime.as_deref().map(|r| &r.dns_override) {
        _ if !enabled => t!("settings.dns.status_disabled"),
        Some(DnsOverrideState::Applied) => t!("settings.dns.status_applied"),
        Some(DnsOverrideState::NeedsConfirmation { previously_confirmed: false, .. }) => {
            t!("settings.dns.status_pending")
        }
        Some(DnsOverrideState::NeedsConfirmation { previously_confirmed: true, .. }) => {
            t!("settings.dns.status_changed")
        }
        // 运行配置还没按新的设置重新生成
        Some(DnsOverrideState::Disabled) | None => t!("settings.dns.status_unknown"),
    };
    let confirm = SettingField::render(|options, _, cx| {
        let Some(pending) = pending_dns_confirmation(cx) else { return div().into_any_element() };
        Button::new("confirm-dns")
            .small()
            .outline()
            .label(SharedString::from(t!("settings.dns.confirm")))
            .disabled(options.is_disabled())
            .on_click(move |_, _, cx| {
                let (uid, fingerprint) = pending.clone();
                models::update_settings(cx, Timing::Immediate, move |s| {
                    s.dns.confirmed.insert(uid.clone(), fingerprint.clone());
                });
            })
            .into_any_element()
    });
    SettingPage::new(t!("settings.dns.title").into_owned()).icon(Icon::from(Lucide::Network)).group(
        SettingGroup::new().items([
            SettingItem::new(
                t!("settings.dns.override").into_owned(),
                switch(|s| s.dns.enable_override, |s, v| s.dns.enable_override = v),
            )
            .description(t!("settings.dns.override_desc").into_owned()),
            SettingItem::new(t!("settings.dns.config").into_owned(), edit_button("edit-dns", dns_dialog::open))
                .description(dns_summary(&config)),
            SettingItem::new(t!("settings.dns.status").into_owned(), confirm)
                .description(status.into_owned())
                .disabled(!enabled),
        ]),
    )
}

/// 当前订阅等待确认的 uid 和指纹
fn pending_dns_confirmation(cx: &App) -> Option<(String, String)> {
    let runtime = app::models(cx).runtime.read(cx).get().clone()?;
    let DnsOverrideState::NeedsConfirmation { fingerprint, .. } = &runtime.dns_override else { return None };
    Some((runtime.profile_uid.as_ref()?.to_string(), fingerprint.clone()))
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

fn tray_page() -> SettingPage {
    SettingPage::new(t!("settings.tray.title").into_owned()).icon(Icon::from(Lucide::Menu)).group(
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
    )
}

fn latency_page() -> SettingPage {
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
    SettingPage::new(t!("settings.latency.title").into_owned()).icon(Icon::from(Lucide::Zap)).group(
        SettingGroup::new().items([
            SettingItem::new(t!("settings.latency.test_url").into_owned(), test_url),
            SettingItem::new(t!("settings.latency.timeout").into_owned(), timeout),
        ]),
    )
}

fn about_page(cx: &App) -> SettingPage {
    let core = app::core(cx);
    let paths = core.paths();
    let log_level = SettingField::dropdown(
        APP_LOG_LEVELS.iter().map(|l| (SharedString::from(l.as_str()), SharedString::from(l.as_str()))).collect(),
        |cx| models::settings(cx).logging.level.as_str().into(),
        |value, cx| {
            if let Some(level) = APP_LOG_LEVELS.into_iter().find(|l| l.as_str() == value.as_ref()) {
                models::update_settings(cx, Timing::Immediate, move |s| s.logging.level = level);
            }
        },
    );
    SettingPage::new(t!("settings.about.title").into_owned()).icon(Icon::from(Lucide::Info)).group(
        SettingGroup::new().items([
            SettingItem::new(t!("settings.about.version").into_owned(), text_field(env!("CARGO_PKG_VERSION").into())),
            SettingItem::new(
                t!("settings.about.data_dir").into_owned(),
                dir_field("data-dir", paths.data_dir().into()),
            ),
            SettingItem::new(t!("settings.about.logs_dir").into_owned(), dir_field("logs-dir", paths.logs_dir())),
            SettingItem::new(t!("settings.about.log_level").into_owned(), log_level),
            SettingItem::new(t!("settings.about.license").into_owned(), text_field("GPL-3.0-only".into())),
        ]),
    )
}

/// 应用设置里的开关
fn switch(get: fn(&AppSettings) -> bool, set: fn(&mut AppSettings, bool)) -> SettingField<bool> {
    SettingField::switch(
        move |cx| get(&models::settings(cx)),
        move |value, cx| models::update_settings(cx, Timing::Immediate, move |s| set(s, value)),
    )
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
    let items = options.iter().map(|(_, key)| (SharedString::from(*key), SharedString::from(t!(*key)))).collect();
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
}

/// clash-base 里的布尔项
fn base_switch(key: &'static str) -> SettingField<bool> {
    SettingField::switch(
        move |cx| models::base(cx).get(key).and_then(|v| v.as_bool()).unwrap_or(false),
        move |value, cx| {
            models::update_base(cx, Timing::Immediate, move |b: &mut ClashBase| {
                b.0.insert(key.into(), value.into());
            });
        },
    )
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
                    .icon(Icon::from(Lucide::FolderOpen))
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
