//! 主窗口的内容：标题栏、侧边导航、当前页面（docs/06-ui.md §3）

mod common;
mod connections;
mod logs;
mod placeholder;
mod profiles;
mod providers;
mod proxies;
mod rules;
mod settings;
mod text_dialog;

use cg_config::AppSettings;
use cg_config::settings::Page;
use cg_core::core::manager::CoreState;
use cg_core::settings::Timing;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu, SidebarMenuItem, SidebarToggleButton};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
};
use rust_i18n::t;

use self::connections::ConnectionsPage;
use self::logs::LogsPage;
use self::placeholder::Placeholder;
use self::profiles::ProfilesPage;
use self::proxies::ProxiesPage;
use self::rules::RulesPage;
use self::settings::SettingsPage;
use crate::app::{self, effects, window};
use crate::{fmt, models};

/// 还没有实现的页面
const PLACEHOLDERS: [Page; 2] = [Page::Home, Page::Tests];

/// 启动时打开的页面：还没有实现的页面换成代理页
pub fn available(page: Page) -> Page {
    if PLACEHOLDERS.contains(&page) { Page::Proxies } else { page }
}

fn page_title(page: Page) -> SharedString {
    let key = match page {
        Page::Home => "nav.home",
        Page::Proxies => "nav.proxies",
        Page::Profiles => "nav.profiles",
        Page::Connections => "nav.connections",
        Page::Rules => "nav.rules",
        Page::Logs => "nav.logs",
        Page::Tests => "nav.tests",
        Page::Settings => "nav.settings",
    };
    t!(key).into()
}

fn page_icon(page: Page) -> Lucide {
    match page {
        Page::Home => Lucide::House,
        Page::Proxies => Lucide::Globe,
        Page::Profiles => Lucide::FileText,
        Page::Connections => Lucide::Cable,
        Page::Rules => Lucide::ListTree,
        Page::Logs => Lucide::ScrollText,
        Page::Tests => Lucide::Gauge,
        Page::Settings => Lucide::Settings,
    }
}

pub struct MainView {
    page: Page,
    quitting: bool,
    focus: FocusHandle,
    proxies: Entity<ProxiesPage>,
    profiles: Entity<ProfilesPage>,
    settings: Entity<SettingsPage>,
    /// 只在显示时存在，离开后释放日志订阅
    logs: Option<Entity<LogsPage>>,
    /// 同上，连接订阅
    connections: Option<Entity<ConnectionsPage>>,
    /// 同上，每次进入时重新拉取规则
    rules: Option<Entity<RulesPage>>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    pub fn new(page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.settings, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.traffic, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, _, cx| effects::apply_theme(cx)),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let proxies = cx.new(ProxiesPage::new);
        let profiles = cx.new(|cx| ProfilesPage::new(window, cx));
        let settings = cx.new(SettingsPage::new);
        let mut view = Self {
            page,
            quitting: false,
            focus,
            proxies,
            profiles,
            settings,
            logs: None,
            connections: None,
            rules: None,
            _subscriptions: subscriptions,
        };
        view.set_page(page, cx);
        view
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn set_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.proxies.update(cx, |proxies, cx| proxies.set_visible(page == Page::Proxies, cx));
        if page != Page::Logs {
            self.logs = None;
        }
        if page != Page::Connections {
            self.connections = None;
        }
        if page != Page::Rules {
            self.rules = None;
        }
        cx.notify();
    }

    /// 退出期间盖住窗口，防止继续操作
    pub fn set_quitting(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = models::settings(cx);
        let collapsed = settings.ui.sidebar_collapsed;
        let mut pages = if settings.ui.menu.is_empty() { Page::ALL.to_vec() } else { settings.ui.menu.clone() };
        // 设置页总要能打开
        if !pages.contains(&Page::Settings) {
            pages.push(Page::Settings);
        }
        let items = pages.into_iter().map(|page| {
            SidebarMenuItem::new(page_title(page))
                .icon(Icon::from(page_icon(page)))
                .active(self.page == page)
                .on_click(cx.listener(move |this, _, _, cx| this.set_page(page, cx)))
        });
        Sidebar::new("nav").collapsed(collapsed).child(SidebarMenu::new().children(items)).footer(
            v_flex().w_full().gap_2().when(!collapsed, |this| this.child(self.render_status(cx))).child(
                SidebarToggleButton::new().collapsed(collapsed).on_click(move |_, _, cx| {
                    models::update_settings(cx, Timing::Immediate, move |s: &mut AppSettings| {
                        s.ui.sidebar_collapsed = !collapsed;
                    });
                }),
            ),
        )
    }

    /// 内核状态和实时速率
    fn render_status(&self, cx: &App) -> impl IntoElement {
        let models = app::models(cx);
        let run = models.run.read(cx).get();
        let traffic = models.traffic.read(cx).get();
        let theme = cx.theme();
        let (key, color): (&str, Hsla) = match &run.core {
            CoreState::Stopped => ("core.stopped", theme.muted_foreground),
            CoreState::Starting { .. } => ("core.starting", theme.warning),
            CoreState::Running { .. } => ("core.running", theme.success),
            CoreState::Reloading { .. } => ("core.reloading", theme.warning),
            CoreState::Stopping => ("core.stopping", theme.warning),
            CoreState::Crashed { .. } => ("core.crashed", theme.danger),
            CoreState::Failed { .. } => ("core.failed", theme.danger),
        };
        let running = run.core.is_running();
        v_flex()
            .w_full()
            .gap_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().size_2().rounded_full().bg(color))
                    .child(SharedString::from(t!(key)))
                    .when_some(run.core_version.clone().filter(|_| running), |this, v| this.child(v)),
            )
            .when(running, |this| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(Icon::from(Lucide::ArrowUp).xsmall())
                        .child(fmt::speed(traffic.up))
                        .child(Icon::from(Lucide::ArrowDown).xsmall().ml_2())
                        .child(fmt::speed(traffic.down)),
                )
            })
    }

    fn render_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Proxies => self.proxies.clone().into_any_element(),
            Page::Profiles => self.profiles.clone().into_any_element(),
            Page::Settings => self.settings.clone().into_any_element(),
            Page::Logs => {
                self.logs.get_or_insert_with(|| cx.new(|cx| LogsPage::new(window, cx))).clone().into_any_element()
            }
            Page::Connections => self
                .connections
                .get_or_insert_with(|| cx.new(|cx| ConnectionsPage::new(window, cx)))
                .clone()
                .into_any_element(),
            Page::Rules => {
                self.rules.get_or_insert_with(|| cx.new(|cx| RulesPage::new(window, cx))).clone().into_any_element()
            }
            page => Placeholder::new(page_title(page), page_icon(page)).into_any_element(),
        }
    }

    fn render_quitting(&self, cx: &App) -> impl IntoElement {
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().background.opacity(0.85))
            .child(h_flex().gap_3().child(Spinner::new()).child(SharedString::from(t!("quitting"))))
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.page {
            Page::Settings => page_title(Page::Settings),
            page => SharedString::from(format!("{} — {}", cg_platform::APP_NAME, page_title(page))),
        };
        let page = self.render_page(window, cx);
        v_flex()
            .id("main")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                TitleBar::new()
                    .on_close_window(|_, window, cx| window::on_close_button(window, cx))
                    .child(div().text_sm().child(title)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(page)),
            )
            .when(self.quitting, |this| this.child(self.render_quitting(cx)))
    }
}
