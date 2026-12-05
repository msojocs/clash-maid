//! 首页（docs/06-ui.md §4）：可以选择显示哪些卡片的网格——当前订阅、当前节点、网络开关、流量、IP 信息、系统信息。
//! 曲线的数据和 IP 信息在 [`HomeModel`] 里，切换页面后保留；内存和连接数只在流量卡片显示时订阅，
//! IP 信息只在它的卡片显示时查询。

use std::cell::Cell;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use cm_config::profile::{ProfileItem, ProfileKind};
use cm_config::settings::{HomeCard, Page, TestSite, UiSettings};
use cm_config::{AppSettings, Profiles};
use cm_core::CoreError;
use cm_core::core::manager::{CoreState, RunMode, RunState};
use cm_core::ipinfo::IpInfo;
use cm_core::proxies::{ProxyView, test_url};
use cm_core::settings::Timing;
use cm_core::streams::ConnectionsView;
use cm_mihomo::TunnelMode;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Div, Entity, Focusable as _, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, px,
};
use rust_i18n::t;
use url::Url;

use super::common::{core_indicator, core_status, delay_badge, empty, opens_dialog, spinner};
use super::proxies::render_delay;
use crate::app::home::{IpLookup, Sample};
use crate::app::{self, notify, window};
use crate::{fmt, models};

const MODES: [TunnelMode; 3] = [TunnelMode::Rule, TunnelMode::Global, TunnelMode::Direct];

const CHART_HEIGHT: f32 = 160.;
const SITE_DIALOG_WIDTH: f32 = 440.;

fn card_key(card: HomeCard) -> &'static str {
    match card {
        HomeCard::Profile => "profile",
        HomeCard::CurrentProxy => "current_proxy",
        HomeCard::Network => "network",
        HomeCard::TestSites => "test_sites",
        HomeCard::Traffic => "traffic",
        HomeCard::IpInfo => "ip_info",
        HomeCard::System => "system",
    }
}

fn card_title(card: HomeCard) -> SharedString {
    t!(format!("home.card.{}", card_key(card))).into()
}

fn card_icon(card: HomeCard) -> Lucide {
    match card {
        HomeCard::Profile => Lucide::FileText,
        HomeCard::CurrentProxy => Lucide::Globe,
        HomeCard::Network => Lucide::Network,
        HomeCard::TestSites => Lucide::Gauge,
        HomeCard::Traffic => Lucide::Activity,
        HomeCard::IpInfo => Lucide::MapPin,
        HomeCard::System => Lucide::Monitor,
    }
}

/// 显示或隐藏一张卡片，保持 [`HomeCard::ALL`] 的顺序
fn toggle_card(card: HomeCard, cx: &mut App) {
    let show = !models::settings(cx).ui.home_cards.contains(&card);
    models::update_settings(cx, Timing::Immediate, move |s: &mut AppSettings| {
        let cards = &mut s.ui.home_cards;
        cards.retain(|c| *c != card);
        if show {
            cards.push(card);
        }
        cards.sort_by_key(|c| HomeCard::ALL.iter().position(|a| a == c));
    });
}

/// IP 信息卡片显示着、内核在运行时，按需要查询出口 IP
fn sync_ip(cx: &mut App) {
    if !models::settings(cx).ui.home_cards.contains(&HomeCard::IpInfo) {
        return;
    }
    let models = app::models(cx);
    if let CoreState::Running { since, .. } = models.run.read(cx).get().core {
        let home = models.home.clone();
        home.update(cx, |home, cx| home.lookup_ip(since, false, cx));
    }
}

fn os_name() -> SharedString {
    static NAME: OnceLock<SharedString> = OnceLock::new();
    NAME.get_or_init(|| cm_platform::os::name().into()).clone()
}

pub struct HomePage {
    memory: Option<u64>,
    connections: Option<Arc<ConnectionsView>>,
    /// 流量卡片显示时订阅内存和连接
    streams: Option<[Task<()>; 2]>,
    _subscriptions: Vec<Subscription>,
}

impl HomePage {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.home, |_, _, cx| cx.notify()),
            cx.observe(&models.geo, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| {
                sync_ip(cx);
                cx.notify();
            }),
            cx.observe(&models.settings, |this, _, cx| {
                this.sync_streams(cx);
                sync_ip(cx);
                cx.notify();
            }),
            cx.observe(&models.base, |_, _, cx| cx.notify()),
            cx.observe(&models.proxies, |_, _, cx| cx.notify()),
            cx.observe(&models.delays, |_, _, cx| cx.notify()),
            cx.observe(&models.profiles, |_, _, cx| cx.notify()),
            cx.observe(&models.profile_status, |_, _, cx| cx.notify()),
            cx.observe(&models.sysproxy, |_, _, cx| cx.notify()),
            cx.observe(&models.traffic, |_, _, cx| cx.notify()),
        ];
        let mut page = Self { memory: None, connections: None, streams: None, _subscriptions: subscriptions };
        page.sync_streams(cx);
        sync_ip(cx);
        page
    }

    fn sync_streams(&mut self, cx: &mut Context<Self>) {
        let wanted = models::settings(cx).ui.home_cards.contains(&HomeCard::Traffic);
        if wanted == self.streams.is_some() {
            return;
        }
        if !wanted {
            self.streams = None;
            self.memory = None;
            self.connections = None;
            return;
        }
        let streams = app::core(cx).streams().clone();
        let mut memory = streams.memory();
        let mut connections = streams.connections();
        self.streams = Some([
            cx.spawn(async move |this, cx| {
                loop {
                    let value = memory.borrow_and_update().inuse;
                    if this.update(cx, |this, cx| this.set_memory(value, cx)).is_err() {
                        break;
                    }
                    if memory.changed().await.is_err() {
                        break;
                    }
                }
            }),
            cx.spawn(async move |this, cx| {
                loop {
                    let view = connections.borrow_and_update().clone();
                    if this.update(cx, |this, cx| this.set_connections(view, cx)).is_err() {
                        break;
                    }
                    if connections.changed().await.is_err() {
                        break;
                    }
                }
            }),
        ]);
    }

    fn set_memory(&mut self, value: u64, cx: &mut Context<Self>) {
        self.memory = Some(value);
        cx.notify();
    }

    fn set_connections(&mut self, view: Arc<ConnectionsView>, cx: &mut Context<Self>) {
        self.connections = Some(view);
        cx.notify();
    }

    fn render_header(&self, cx: &App) -> impl IntoElement {
        h_flex().px_4().py_3().gap_2().justify_end().border_b_1().border_color(cx.theme().border).child(
            Button::new("cards")
                .small()
                .ghost()
                .cursor_pointer()
                .icon(Icon::from(Lucide::LayoutGrid))
                .label(SharedString::from(t!("home.cards")))
                .dropdown_menu_with_anchor(Anchor::TopRight, |menu, _, cx| {
                    let shown = models::settings(cx).ui.home_cards.clone();
                    HomeCard::ALL.into_iter().fold(menu, |menu, card| {
                        menu.item(
                            PopupMenuItem::new(card_title(card))
                                .checked(shown.contains(&card))
                                .on_click(move |_, _, cx| toggle_card(card, cx)),
                        )
                    })
                }),
        )
    }

    fn render_card(&self, card: HomeCard, cx: &mut Context<Self>) -> AnyElement {
        let (actions, body) = match card {
            HomeCard::Profile => profile_card(cx),
            HomeCard::CurrentProxy => proxy_card(cx),
            HomeCard::Network => (None, network_card(cx)),
            HomeCard::TestSites => test_sites_card(cx),
            HomeCard::Traffic => (None, self.traffic_card(cx)),
            HomeCard::IpInfo => ip_card(cx),
            HomeCard::System => system_card(cx),
        };
        let frame = frame(card, actions, cx).child(body);
        if card == HomeCard::Traffic { frame.col_span_full() } else { frame }.into_any_element()
    }

    fn traffic_card(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let models = app::models(cx);
        let running = models.run.read(cx).get().core.is_running();
        let traffic = *models.traffic.read(cx).get();
        let (up_color, down_color) = (theme.green, theme.blue);
        let speed = |icon: Lucide, color: Hsla, label: SharedString, value: u64| {
            h_flex()
                .gap_2()
                .child(Icon::from(icon).small().text_color(color))
                .child(div().text_xs().text_color(theme.muted_foreground).child(label))
                .child(div().font_semibold().child(fmt::speed(value)))
        };

        // 新版内核的流量推送带总量，旧版只能从连接快照里取
        let totals = match &self.connections {
            Some(c) if traffic.up_total == 0 && traffic.down_total == 0 => (c.upload_total, c.download_total),
            _ => (traffic.up_total, traffic.down_total),
        };
        let dash = || "—".to_owned();
        let stats = [
            (t!("home.upload_total"), if running { fmt::bytes(totals.0) } else { dash() }),
            (t!("home.download_total"), if running { fmt::bytes(totals.1) } else { dash() }),
            (
                t!("home.connections"),
                self.connections.as_ref().filter(|_| running).map(|c| c.active.len().to_string()).unwrap_or_else(dash),
            ),
            (t!("home.memory"), self.memory.filter(|m| running && *m > 0).map(fmt::bytes).unwrap_or_else(dash)),
        ];

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_6()
                    .child(speed(Lucide::ArrowUp, up_color, t!("home.upload").into(), traffic.up))
                    .child(speed(Lucide::ArrowDown, down_color, t!("home.download").into(), traffic.down)),
            )
            .when(models::settings(cx).ui.traffic_graph, |this| {
                this.child(div().h(px(CHART_HEIGHT)).child(traffic_chart(up_color, down_color, cx)))
            })
            .child(div().grid().grid_cols(4).gap_3().children(stats.into_iter().map(|(label, value)| {
                v_flex()
                    .gap_1()
                    .min_w_0()
                    .child(div().text_xs().text_color(theme.muted_foreground).child(SharedString::from(label)))
                    .child(div().truncate().font_semibold().child(value))
            })))
            .into_any_element()
    }
}

impl Render for HomePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cards: Vec<AnyElement> =
            models::settings(cx).ui.home_cards.clone().into_iter().map(|c| self.render_card(c, cx)).collect();
        let body = if cards.is_empty() {
            empty(Lucide::LayoutGrid, t!("home.no_cards"), Some(t!("home.no_cards_desc").into())).into_any_element()
        } else {
            div()
                .id("home")
                .size_full()
                .p_4()
                .overflow_y_scrollbar()
                .child(div().grid().grid_cols(2).gap_3().children(cards))
                .into_any_element()
        };
        v_flex().size_full().child(self.render_header(cx)).child(div().flex_1().min_h_0().child(body))
    }
}

/// 卡片的边框和标题行
fn frame(card: HomeCard, actions: Option<AnyElement>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex().p_3().gap_3().min_w_0().rounded(theme.radius_lg).border_1().border_color(theme.border).child(
        h_flex()
            .h_6()
            .gap_2()
            .child(Icon::from(card_icon(card)).small().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().font_semibold().child(card_title(card)))
            .children(actions),
    )
}

/// 卡片里的说明文字，例如内核没有运行
fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_sm().text_color(cx.theme().muted_foreground).child(text.into())
}

fn profile_card(cx: &App) -> (Option<AnyElement>, AnyElement) {
    let models = app::models(cx);
    let profiles: Arc<Profiles> = models.profiles.read(cx).get().clone();
    let open = Button::new("open-profiles")
        .xsmall()
        .ghost()
        .cursor_pointer()
        .icon(Icon::from(Lucide::ChevronRight))
        .tooltip(SharedString::from(t!("home.open_profiles")))
        .on_click(|_, _, cx| window::go(Page::Profiles, cx))
        .into_any_element();
    let Some(item) = profiles.current.as_ref().and_then(|uid| profiles.find(uid.as_str())) else {
        let body = v_flex().gap_2().items_start().child(hint(t!("home.no_profile"), cx)).child(
            Button::new("import")
                .small()
                .primary()
                .cursor_pointer()
                .icon(Icon::from(Lucide::Plus))
                .label(SharedString::from(t!("home.import_profile")))
                .on_click(|_, _, cx| window::go(Page::Profiles, cx)),
        );
        return (Some(open), body.into_any_element());
    };
    let status = models.profile_status.read(cx).get().get(&item.uid).cloned();
    (Some(open), profile_body(item, status.as_ref(), cx).into_any_element())
}

fn profile_body(item: &ProfileItem, status: Option<&cm_core::profiles::TaskStatus>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let remote = item.kind == ProfileKind::Remote;
    let running = status.is_some_and(|s| s.running);
    let error = status.and_then(|s| s.last_error.as_ref());
    let source = if remote {
        item.url.as_deref().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_owned))
    } else {
        item.desc.clone()
    };
    let usage = item.extra.as_ref().filter(|u| u.total > 0 || u.expire > 0);

    let state: AnyElement = if running {
        h_flex().gap_2().child(spinner().xsmall()).child(SharedString::from(t!("home.updating"))).into_any_element()
    } else if let Some(error) = error {
        div()
            .min_w_0()
            .truncate()
            .text_color(theme.danger)
            .child(format!("{}: {}", notify::error_title(error), error.detail))
            .into_any_element()
    } else if let Some(updated) = item.updated {
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(updated);
        div()
            .child(SharedString::from(t!("profiles.updated_ago", ago = fmt::ago(then, SystemTime::now()))))
            .into_any_element()
    } else {
        div().into_any_element()
    };

    v_flex()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().text_lg().font_semibold().child(item.name.clone()))
                .child(Tag::secondary().small().outline().child(SharedString::from(if remote {
                    t!("profiles.remote")
                } else {
                    t!("profiles.local")
                }))),
        )
        .when_some(source, |this, source| {
            this.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(source))
        })
        .when_some(usage, |this, usage| {
            let percent = if usage.total > 0 { usage.used() as f32 / usage.total as f32 * 100.0 } else { 0.0 };
            this.child(
                v_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when(usage.total > 0, |this| {
                        this.child(Progress::new("usage").xsmall().value(percent)).child(SharedString::from(t!(
                            "profiles.usage",
                            used = fmt::bytes(usage.used()),
                            total = fmt::bytes(usage.total)
                        )))
                    })
                    .when(usage.expire > 0, |this| {
                        this.child(SharedString::from(t!("profiles.expires", date = fmt::date(usage.expire))))
                    }),
            )
        })
        .child(
            h_flex()
                .gap_2()
                .justify_between()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().min_w_0().flex_1().child(state))
                .when(remote, |this| {
                    let uid = item.uid.clone();
                    this.child(
                        Button::new("update-profile")
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::RefreshCw))
                            .loading_icon(Icon::from(Lucide::RefreshCw))
                            .label(SharedString::from(t!("profiles.update")))
                            .loading(running)
                            .disabled(running)
                            .when(!running, |this| this.cursor_pointer())
                            .on_click(move |_, _, cx| app::update_profile(uid.clone(), cx)),
                    )
                }),
        )
}

fn proxy_card(cx: &App) -> (Option<AnyElement>, AnyElement) {
    let models = app::models(cx);
    let run = models.run.read(cx).get();
    if !run.core.is_running() {
        return (None, hint(t!("core.not_running"), cx).into_any_element());
    }
    let view: Arc<ProxyView> = models.proxies.read(cx).get().clone();
    if view.mode == TunnelMode::Direct {
        return (None, hint(t!("proxies.direct"), cx).into_any_element());
    }
    let Some(group) = models.home.read(cx).group(&view).cloned() else {
        return (None, hint(t!("proxies.empty"), cx).into_any_element());
    };

    let theme = cx.theme();
    let settings = models::settings(cx);
    let url = test_url(None, Some(&group.group), &settings.latency);
    let delays = models.delays.read(cx).get();
    let name = group.name().to_owned();
    let testing = models.home.read(cx).is_testing_group(&name);
    let now = group.group.now.clone();
    let member = now.as_deref().and_then(|n| group.member(n));
    let chain = view.chain(&name);

    let test = {
        let name = name.clone();
        Button::new("test-group")
            .xsmall()
            .ghost()
            .icon(Icon::from(Lucide::Zap))
            .tooltip(SharedString::from(t!("proxies.test_group")))
            .loading(testing)
            .disabled(testing)
            .when(!testing, |this| this.cursor_pointer())
            .on_click(move |_, _, cx| {
                let home = app::models(cx).home.clone();
                home.update(cx, |home, cx| home.test_group(name.clone(), cx));
            })
            .into_any_element()
    };

    let group_menu = Button::new("pick-group")
        .small()
        .outline()
        .cursor_pointer()
        .label(name.clone())
        .dropdown_caret(true)
        .dropdown_menu(|menu, _, cx| {
            let models = app::models(cx);
            let view = models.proxies.read(cx).get().clone();
            let current = models.home.read(cx).group(&view).map(|g| g.name().to_owned());
            let home = models.home.clone();
            view.visible_groups()
                .fold(menu, |menu, g| {
                    let (name, home) = (g.name().to_owned(), home.clone());
                    menu.item(
                        PopupMenuItem::new(name.clone())
                            .checked(current.as_deref() == Some(name.as_str()))
                            .on_click(move |_, _, cx| home.update(cx, |home, cx| home.set_group(name.clone(), cx))),
                    )
                })
                .scrollable(true)
                .max_h(px(360.))
        });

    let selectable = group.group.kind.is_selectable();
    let node_menu = Button::new("pick-node")
        .small()
        .outline()
        .label(now.clone().unwrap_or_else(|| "—".to_owned()))
        .dropdown_caret(true)
        .disabled(!selectable)
        .when(selectable, |this| this.cursor_pointer())
        .dropdown_menu({
            let name = name.clone();
            move |menu, _, cx| {
                let view = app::models(cx).proxies.read(cx).get().clone();
                let Some(group) = view.group(&name) else {
                    return menu;
                };
                let now = group.group.now.clone();
                group
                    .members
                    .iter()
                    .fold(menu, |menu, m| {
                        let (group, node) = (name.clone(), m.name().to_owned());
                        menu.item(
                            PopupMenuItem::new(node.clone())
                                .checked(now.as_deref() == Some(node.as_str()))
                                .on_click(move |_, _, cx| app::select_proxy(group.clone(), node.clone(), cx)),
                        )
                    })
                    .scrollable(true)
                    .max_h(px(360.))
            }
        });

    // 最终的出站：组里选的可能还是一个组
    let outbound = chain.last().copied().or(now.as_deref());
    let kind = outbound.and_then(|n| view.proxies.get(n)).map(|p| p.kind.as_str().to_owned());
    let delay = member.and_then(|m| m.proxy()).and_then(|p| delays.get(p, &url));
    let testable = member.is_some_and(|m| m.is_testable());

    let body = v_flex()
        .gap_3()
        .child(h_flex().gap_2().child(group_menu).child(node_menu))
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_lg()
                        .font_semibold()
                        .child(outbound.map(str::to_owned).unwrap_or_else(|| "—".to_owned())),
                )
                .when_some(kind, |this, kind| this.child(Tag::secondary().small().child(kind)))
                .when(testable, |this| {
                    this.child(div().text_sm().child(render_delay(
                        0,
                        &name,
                        now.as_deref().unwrap_or_default(),
                        delay.as_ref(),
                        cx,
                    )))
                }),
        )
        .when(chain.len() > 1, |this| {
            let path = std::iter::once(name.as_str()).chain(chain.iter().copied()).collect::<Vec<_>>().join(" → ");
            this.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(path))
        })
        .into_any_element();
    (Some(test), body)
}

fn network_card(cx: &App) -> AnyElement {
    let theme = cx.theme();
    let models = app::models(cx);
    let settings = models::settings(cx);
    let run = models.run.read(cx).get();
    let status = models.sysproxy.read(cx).get();
    let mode = models::base(cx).mode().to_owned();

    let buttons = MODES.iter().map(|m| {
        Button::new(m.as_str())
            .cursor_pointer()
            .label(SharedString::from(t!(format!("mode.{}", m.as_str()))))
            .selected(mode == m.as_str())
    });
    let modes = ButtonGroup::new("mode").outline().compact().small().children(buttons).on_click(
        |selected: &Vec<usize>, _, cx| {
            if let Some(&ix) = selected.first() {
                app::set_mode(MODES[ix], cx);
            }
        },
    );

    let sysproxy_desc = if let Some(error) = &status.error {
        error.clone()
    } else if status.no_port {
        t!("settings.sysproxy.no_port").into_owned()
    } else if !status.honored && status.backend.is_some() {
        t!("settings.sysproxy.not_honored").into_owned()
    } else {
        t!("settings.sysproxy.enable_desc").into_owned()
    };
    let sysproxy_warn = status.error.is_some() || status.no_port || (!status.honored && status.backend.is_some());
    let tun = settings.tun.enable;
    let service_available = app::models(cx).service.read(cx).available();
    let tun_desc = if run.tun_capable {
        t!("settings.tun.enable_desc")
    } else if service_available {
        t!("settings.tun.needs_service")
    } else {
        t!("core.tun_unavailable")
    };

    let row = |label: SharedString, desc: String, warn: bool, switch: Switch| {
        h_flex()
            .gap_3()
            .child(
                v_flex().flex_1().min_w_0().child(div().text_sm().child(label)).child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(if warn { theme.warning } else { theme.muted_foreground })
                        .child(desc),
                ),
            )
            .child(switch)
    };

    v_flex()
        .gap_3()
        .child(modes)
        .child(row(
            t!("settings.sysproxy.enable").into(),
            sysproxy_desc,
            sysproxy_warn,
            Switch::new("sysproxy")
                .cursor_pointer()
                .checked(settings.system_proxy.enable)
                .disabled(status.no_port && !settings.system_proxy.enable)
                .on_click(|&checked, _, cx| app::set_system_proxy(checked, cx)),
        ))
        .child(row(
            t!("settings.tun.enable").into(),
            tun_desc.into_owned(),
            !run.tun_capable,
            Switch::new("tun")
                .cursor_pointer()
                .checked(tun)
                // 需要服务时点开关会先提示安装
                .disabled(!run.tun_capable && !service_available && !tun)
                .on_click(|&checked, _, cx| app::set_tun(checked, cx)),
        ))
        .into_any_element()
}

fn traffic_chart(up: Hsla, down: Hsla, cx: &App) -> impl IntoElement {
    let samples = app::models(cx).home.read(cx).history().padded();
    let (up_name, down_name): (SharedString, SharedString) = (t!("home.upload").into(), t!("home.download").into());
    AreaChart::new(samples)
        .x(|s: &Sample| s.time.clone())
        .y(|s: &Sample| s.up as f64)
        .stroke(up)
        .fill(up.opacity(0.15))
        .linear()
        .name(up_name)
        .y(|s: &Sample| s.down as f64)
        .stroke(down)
        .fill(down.opacity(0.15))
        .linear()
        .name(down_name)
        .x_axis(false)
        .y_axis(true)
        .y_tick_count(3)
        .y_tick_format(|v| fmt::speed(v.max(0.) as u64))
        .tooltip_value(|_, _, v| fmt::speed(v.max(0.) as u64).into())
        .appear(false)
}

fn ip_card(cx: &App) -> (Option<AnyElement>, AnyElement) {
    let models = app::models(cx);
    let CoreState::Running { since, .. } = models.run.read(cx).get().core else {
        return (None, hint(t!("core.not_running"), cx).into_any_element());
    };
    let home = models.home.read(cx);
    let (lookup, hidden) = (home.ip(), home.ip_hidden());

    let actions = h_flex()
        .gap_1()
        .child(
            Button::new("toggle-ip")
                .xsmall()
                .ghost()
                .cursor_pointer()
                .icon(Icon::from(if hidden { Lucide::EyeOff } else { Lucide::Eye }))
                .tooltip(SharedString::from(if hidden { t!("home.ip.show") } else { t!("home.ip.hide") }))
                .on_click(move |_, _, cx| {
                    let home = app::models(cx).home.clone();
                    home.update(cx, |home, cx| home.set_ip_hidden(!hidden, cx));
                }),
        )
        .child(
            Button::new("refresh-ip")
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::RefreshCw))
                .loading_icon(Icon::from(Lucide::RefreshCw))
                .tooltip(SharedString::from(t!("common.refresh")))
                .loading(lookup.is_loading())
                .disabled(lookup.is_loading())
                .when(!lookup.is_loading(), |this| this.cursor_pointer())
                .on_click(move |_, _, cx| {
                    let home = app::models(cx).home.clone();
                    home.update(cx, |home, cx| home.lookup_ip(since, true, cx));
                }),
        )
        .into_any_element();

    let body = match (&lookup.info, &lookup.error) {
        (Some(info), _) => ip_body(info, lookup, hidden, cx).into_any_element(),
        (None, Some(e)) => error_line("ip-error", e, cx).text_sm().into_any_element(),
        (None, None) => h_flex()
            .gap_2()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(spinner().xsmall())
            .child(SharedString::from(t!("home.ip.looking_up")))
            .into_any_element(),
    };
    (Some(actions), body)
}

fn ip_body(info: &IpInfo, lookup: &IpLookup, hidden: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let dash = || "—".to_owned();
    let mut place: Vec<&str> = Vec::new();
    for part in [&info.city, &info.region].into_iter().flatten() {
        if !place.contains(&part.as_str()) {
            place.push(part);
        }
    }
    let asn = info.asn.map(|n| match info.as_name.as_ref().filter(|name| Some(*name) != info.isp.as_ref()) {
        Some(name) => format!("AS{n} {name}"),
        None => format!("AS{n}"),
    });
    let text = |value: Option<String>| div().min_w_0().truncate().child(value.unwrap_or_else(dash)).into_any_element();
    let rows: [(SharedString, AnyElement); 5] = [
        (t!("home.ip.country").into(), text(info.country.clone().or_else(|| info.country_code.clone()))),
        (t!("home.ip.location").into(), text(Some(place.join(", ")).filter(|p| !p.is_empty()))),
        (t!("home.ip.isp").into(), text(info.isp.clone())),
        (t!("home.ip.asn").into(), text(asn)),
        (t!("home.ip.timezone").into(), text(info.timezone.clone())),
    ];
    // 重新查询失败时显示错误，之前的结果还在
    let footer = match &lookup.error {
        Some(e) => error_line("ip-error", e, cx).into_any_element(),
        None => div()
            .truncate()
            .text_color(theme.muted_foreground)
            .when_some(lookup.updated, |this, updated| {
                this.child(SharedString::from(t!(
                    "home.ip.source",
                    source = info.source,
                    ago = fmt::ago(updated, SystemTime::now())
                )))
            })
            .into_any_element(),
    };

    v_flex()
        .gap_3()
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(div().flex_1().min_w_0().truncate().text_lg().font_semibold().child(if hidden {
                    "••••••••".to_owned()
                } else {
                    info.ip.to_string()
                }))
                .when_some(info.country_code.clone().filter(|_| info.country.is_some()), |this, code| {
                    this.child(Tag::secondary().small().child(code))
                }),
        )
        .child(info_rows(rows, cx))
        .child(div().text_xs().child(footer))
}

/// 一行错误，完整的内容在提示里
fn error_line(id: &'static str, error: &CoreError, cx: &App) -> Stateful<Div> {
    let detail = format!("{}: {}", notify::error_title(error), error.detail);
    div()
        .id(id)
        .min_w_0()
        .truncate()
        .text_color(cx.theme().danger)
        .child(detail.clone())
        .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx))
}

/// 左边名称、右边值的几行
fn info_rows(rows: impl IntoIterator<Item = (SharedString, AnyElement)>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex().gap_2().text_sm().children(rows.into_iter().map(|(label, value)| {
        h_flex()
            .gap_3()
            .justify_between()
            .child(div().flex_shrink_0().text_color(theme.muted_foreground).child(label))
            .child(value)
    }))
}

fn system_card(cx: &App) -> (Option<AnyElement>, AnyElement) {
    let run: Arc<RunState> = app::models(cx).run.read(cx).get().clone();
    let (state, color) = core_status(&run.core, cx);
    let mode = match &run.core {
        CoreState::Starting { mode } | CoreState::Running { mode, .. } | CoreState::Reloading { mode } => Some(*mode),
        _ => None,
    };
    let uptime = match &run.core {
        CoreState::Running { since, .. } => {
            SystemTime::now().duration_since(*since).ok().map(|d| fmt::duration(d.as_secs()))
        }
        _ => None,
    };
    let running = run.core.is_running();
    let reloading = matches!(run.core, CoreState::Reloading { .. });
    let busy = matches!(run.core, CoreState::Starting { .. } | CoreState::Stopping);

    let action = if running {
        Button::new("restart-core")
            .xsmall()
            .ghost()
            .icon(Icon::from(Lucide::RotateCw))
            .loading_icon(Icon::from(Lucide::RotateCw))
            .tooltip(SharedString::from(t!("command.restart_core")))
            .loading(reloading)
            .disabled(reloading)
            .when(!reloading, |this| this.cursor_pointer())
            .on_click(|_, _, cx| app::run(crate::command::Command::RestartCore, cx))
    } else {
        Button::new("start-core")
            .xsmall()
            .ghost()
            .icon(Icon::from(Lucide::Play))
            .tooltip(SharedString::from(t!("core.start")))
            .loading(busy)
            .disabled(busy)
            .when(!busy, |this| this.cursor_pointer())
            .on_click(|_, _, cx| app::start_core(cx))
    };

    let dash = || "—".to_owned();
    let rows: [(SharedString, AnyElement); 6] = [
        (
            t!("home.core_state").into(),
            h_flex().gap_2().child(core_indicator(&run.core, color, cx)).child(state).into_any_element(),
        ),
        (
            t!("settings.core.version").into(),
            div().child(run.core_version.clone().filter(|_| running).unwrap_or_else(dash)).into_any_element(),
        ),
        (
            t!("home.run_mode").into(),
            div()
                .child(match mode {
                    Some(RunMode::Sidecar) => t!("home.run_mode_sidecar").into_owned(),
                    Some(RunMode::Service) => t!("home.run_mode_service").into_owned(),
                    None => dash(),
                })
                .into_any_element(),
        ),
        (t!("home.uptime").into(), div().child(uptime.unwrap_or_else(dash)).into_any_element()),
        (t!("home.app_version").into(), div().child(env!("CARGO_PKG_VERSION")).into_any_element()),
        (t!("home.os").into(), div().min_w_0().truncate().child(os_name()).into_any_element()),
    ];

    (Some(action.into_any_element()), info_rows(rows, cx).into_any_element())
}

// ---------------------------------------------------------------------------
// 网站测试卡片（ui.test_sites，对应 CVR 的 test_list）

fn test_site(url: String, cx: &mut App) {
    let models = app::models(cx).clone();
    if models.run.read(cx).get().core.is_running() {
        models.home.update(cx, |home, cx| home.test_site(url, cx));
    }
}

fn test_all_sites(cx: &mut App) {
    let models = app::models(cx).clone();
    if models.run.read(cx).get().core.is_running() {
        let urls: Vec<String> = models::settings(cx).ui.test_sites.iter().map(|s| s.url.clone()).collect();
        models.home.update(cx, |home, cx| home.test_all_sites(urls, cx));
    }
}

fn save_sites(sites: Vec<TestSite>, cx: &mut App) {
    models::update_settings(cx, Timing::Immediate, move |s: &mut AppSettings| s.ui.test_sites = sites.clone());
}

fn remove_site(site: &TestSite, cx: &mut App) {
    let mut sites = models::settings(cx).ui.test_sites.clone();
    if let Some(ix) = sites.iter().position(|s| s == site) {
        sites.remove(ix);
        save_sites(sites, cx);
    }
}

/// 补上省略的 `https://`，只接受带主机名的 http(s) 地址。返回地址和主机名
fn parse_site_url(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let text = if text.contains("://") { text.to_owned() } else { format!("https://{text}") };
    let url = Url::parse(&text).ok()?;
    let host = url.host_str().filter(|h| !h.is_empty())?.to_owned();
    matches!(url.scheme(), "http" | "https").then_some((text, host))
}

fn site_host(url: &str) -> String {
    Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| url.to_owned())
}

fn test_sites_card(cx: &App) -> (Option<AnyElement>, AnyElement) {
    let models = app::models(cx);
    let running = models.run.read(cx).get().core.is_running();
    let testing = models.home.read(cx).is_testing_all_sites();
    let sites = models::settings(cx).ui.test_sites.clone();
    let is_default = sites == UiSettings::default().test_sites;

    let actions = h_flex()
        .gap_1()
        .when(!is_default, |this| {
            this.child(
                Button::new("home-restore-sites")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::Undo2))
                    .tooltip(SharedString::from(t!("home.sites.restore_defaults")))
                    .on_click(|_, _, cx| save_sites(UiSettings::default().test_sites, cx)),
            )
        })
        .child(
            Button::new("home-add-site")
                .xsmall()
                .ghost()
                .cursor_pointer()
                .icon(Icon::from(Lucide::Plus))
                .tooltip(SharedString::from(t!("home.sites.add")))
                .on_click(|_, window, cx| open_site_dialog(None, window, cx)),
        )
        .child(
            Button::new("home-test-all-sites")
                .xsmall()
                .ghost()
                .icon(Icon::from(Lucide::Zap))
                .tooltip(SharedString::from(t!("home.sites.test_all")))
                .loading(testing)
                .disabled(!running || sites.is_empty() || testing)
                .when(running && !sites.is_empty() && !testing, |this| this.cursor_pointer())
                .on_click(|_, _, cx| test_all_sites(cx)),
        )
        .into_any_element();

    let body = if sites.is_empty() {
        v_flex()
            .gap_2()
            .items_start()
            .child(hint(t!("home.sites.empty"), cx))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("home-empty-restore-sites")
                            .small()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Undo2))
                            .label(SharedString::from(t!("home.sites.restore_defaults")))
                            .on_click(|_, _, cx| save_sites(UiSettings::default().test_sites, cx)),
                    )
                    .child(
                        Button::new("home-empty-add-site")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::Plus))
                            .label(SharedString::from(t!("home.sites.add")))
                            .on_click(|_, window, cx| open_site_dialog(None, window, cx)),
                    ),
            )
            .into_any_element()
    } else {
        let items = sites.iter().enumerate().map(|(ix, site)| render_site_item(ix, site, running, cx));
        div().grid().grid_cols(2).gap_2().children(items).into_any_element()
    };

    (Some(actions), body)
}

fn render_site_item(ix: usize, site: &TestSite, running: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let result = app::models(cx).home.read(cx).site_result(&site.url);
    let url = site.url.clone();
    let badge_url = url.clone();
    let menu_site = site.clone();
    h_flex()
        .id(("home-site", ix))
        .px_2p5()
        .py_2()
        .gap_2()
        .min_w_0()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .when(running, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .on_click(move |_, _, cx| test_site(url.clone(), cx))
        })
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().font_medium().truncate().child(site.name.clone()))
                .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(site_host(&site.url))),
        )
        .child(delay_badge(("home-site-delay", ix), result, cx, move |cx| test_site(badge_url.clone(), cx)).text_xs())
        .child(
            div().id(("home-site-menu-wrap", ix)).on_click(|_, _, cx| cx.stop_propagation()).child(
                Button::new(("home-site-menu", ix))
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::EllipsisVertical))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let (edit, remove) = (menu_site.clone(), menu_site.clone());
                        menu.item(
                            PopupMenuItem::new(SharedString::from(t!("common.edit")))
                                .icon(Icon::from(Lucide::SquarePen))
                                .on_click(opens_dialog(move |window, cx| {
                                    open_site_dialog(Some(edit.clone()), window, cx)
                                })),
                        )
                        .item(
                            PopupMenuItem::new(SharedString::from(t!("common.delete")))
                                .icon(Icon::from(Lucide::Trash))
                                .on_click(move |_, _, cx| remove_site(&remove, cx)),
                        )
                    }),
            ),
        )
}

fn open_site_dialog(original: Option<TestSite>, window: &mut Window, cx: &mut App) {
    let title = SharedString::from(if original.is_some() { t!("home.sites.edit") } else { t!("home.sites.add") });
    let radial = super::common::RadialDialog::new();
    let view = cx.new(|cx| SiteDialog::new(original, radial.clone(), window, cx));
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            view.read(cx).name.focus_handle(cx).focus(window, cx);
        }
        let view_ok = view.clone();
        radial
            .apply(dialog, SITE_DIALOG_WIDTH, window, cx)
            .title(title.clone())
            .overlay_closable(false)
            .on_ok(move |_, _, cx| view_ok.update(cx, |view, cx| view.save(cx)))
            .child(view.clone())
    });
}

struct SiteDialog {
    name: Entity<InputState>,
    url: Entity<InputState>,
    original: Option<TestSite>,
    error: Option<SharedString>,
    radial: super::common::RadialDialog,
}

impl SiteDialog {
    fn new(
        original: Option<TestSite>,
        radial: super::common::RadialDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (name, url) = original.as_ref().map(|s| (s.name.clone(), s.url.clone())).unwrap_or_default();
        let name =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("home.sites.name_placeholder")).default_value(name));
        let url =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("home.sites.url_placeholder")).default_value(url));
        Self { name, url, original, error: None, radial }
    }

    fn save(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((url, host)) = parse_site_url(&self.url.read(cx).value()) else {
            self.error = Some(t!("home.sites.invalid_url").into());
            cx.notify();
            return false;
        };
        let name = self.name.read(cx).value().trim().to_owned();
        let site = TestSite { name: if name.is_empty() { host } else { name }, url };
        let mut sites = models::settings(cx).ui.test_sites.clone();
        match self.original.as_ref().and_then(|o| sites.iter().position(|s| s == o)) {
            Some(ix) => sites[ix] = site,
            None => sites.push(site),
        }
        save_sites(sites, cx);
        true
    }
}

impl Render for SiteDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(
                Form::vertical()
                    .child(Field::new().label(SharedString::from(t!("home.sites.name"))).child(Input::new(&self.name)))
                    .child(Field::new().label(SharedString::from(t!("home.sites.url"))).child(Input::new(&self.url))),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(
                DialogFooter::new()
                    .child(
                        Button::new("cancel")
                            .cursor_pointer()
                            .label(SharedString::from(t!("common.cancel")))
                            .on_click(cx.listener(|this, _, window, cx| this.radial.close(window, cx))),
                    )
                    .child(
                        Button::new("save")
                            .primary()
                            .cursor_pointer()
                            .label(SharedString::from(t!("common.save")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.save(cx) {
                                    this.radial.close(window, cx);
                                }
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_urls() {
        let parsed = |text| parse_site_url(text).map(|(url, host)| format!("{url} {host}"));
        assert_eq!(parsed(" github.com "), Some("https://github.com github.com".into()));
        assert_eq!(parsed("http://127.0.0.1:8080/x"), Some("http://127.0.0.1:8080/x 127.0.0.1".into()));
        for bad in ["", "   ", "ftp://example.com", "https://", "a b"] {
            assert_eq!(parsed(bad), None, "{bad:?}");
        }
        assert_eq!(site_host("https://www.wikipedia.org/wiki"), "www.wikipedia.org");
        assert_eq!(site_host("not a url"), "not a url");
    }
}
