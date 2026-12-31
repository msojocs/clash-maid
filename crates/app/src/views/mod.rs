//! 主窗口的内容：标题栏、侧边导航、当前页面（docs/06-ui.md §3）

mod common;
mod connections;
mod dns_dialog;
mod group_form;
mod home;
mod logs;
mod profile_editor;
mod profile_info;
mod profiles;
mod providers;
mod proxies;
mod proxy_form;
mod rule_form;
mod rules;
mod seq_editor;
mod settings;
mod text_dialog;
mod unlock;

use std::time::Duration;

use cm_config::AppSettings;
use cm_config::settings::Page;
use cm_core::settings::Timing;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::motion::{MotionStatus, Transition, transition_with_status};
use gpui_kit::component::animation::ease_out_cubic;
use gpui_kit::component::sidebar::{Sidebar, SidebarItem, SidebarMenu, SidebarMenuItem, SidebarToggleButton};
use gpui_kit::component::{ActiveTheme as _, Collapsible, Icon, Sizable as _, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, Context, ElementId, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, Task,
    Window, div, px, rems,
};
use rust_i18n::t;

use self::connections::ConnectionsPage;
use self::home::HomePage;
use self::logs::LogsPage;
use self::profiles::ProfilesPage;
use self::proxies::ProxiesPage;
use self::rules::RulesPage;
use self::settings::SettingsPage;
use self::unlock::UnlockPage;
use crate::app::{self, effects, hotkeys, window};
use crate::{fmt, models};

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
        Page::Tests => Lucide::LockOpen,
        Page::Settings => Lucide::Settings,
    }
}

/// 页面切换滑动动画时长与起始垂直位移
const PAGE_TRANSITION_DURATION: Duration = Duration::from_millis(200);
const PAGE_SLIDE_PX: f32 = 20.0;
const NAV_ROW_REM: f32 = 2.25;
const NAV_GAP_REM: f32 = 0.75;
const NAV_INDICATOR_REM: f32 = 1.125;

/// SidebarMenu 只支持静态选中背景，也不提供左侧选中指示滑块。
/// 这里在同一滚动区域内叠加：过渡时在菜单底层垫一层滑动背景（到位后交回 SidebarMenuItem 绘制选中态），
/// 并在左侧始终叠加一条随选中项平滑滑动的小指示滑块。
#[derive(Clone)]
struct NavMenu {
    menu: SidebarMenu,
    /// `(当前视觉行号, 是否正在过渡滑动)`
    selection: Option<(f32, bool)>,
}

impl Collapsible for NavMenu {
    fn collapsed(mut self, collapsed: bool) -> Self {
        self.menu = self.menu.collapsed(collapsed);
        self
    }

    fn is_collapsed(&self) -> bool {
        self.menu.is_collapsed()
    }
}

impl SidebarItem for NavMenu {
    fn render(self, id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let row_top = |row: f32| rems(row * (NAV_ROW_REM + NAV_GAP_REM));
        div()
            .relative()
            .w_full()
            .when_some(self.selection.filter(|&(_, sliding)| sliding), |this, (row, _)| {
                this.child(
                    div()
                        .absolute()
                        .top(row_top(row))
                        .w_full()
                        .h(rems(NAV_ROW_REM))
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().tokens.sidebar_accent),
                )
            })
            .child(self.menu.render(id, window, cx))
            .when_some(self.selection, |this, (row, _)| {
                this.child(
                    div().absolute().top(row_top(row)).left_0().h(rems(NAV_ROW_REM)).flex().items_center().child(
                        div()
                            .w(px(3.0))
                            .h(rems(NAV_INDICATOR_REM))
                            .rounded_full()
                            .bg(cx.theme().tokens.sidebar_primary),
                    ),
                )
            })
    }
}

fn sidebar_pages(cx: &App) -> Vec<Page> {
    let settings = models::settings(cx);
    let mut pages = if settings.ui.menu.is_empty() { Page::ALL.to_vec() } else { settings.ui.menu.clone() };
    // 设置页总要能打开
    if !pages.contains(&Page::Settings) {
        pages.push(Page::Settings);
    }
    pages
}

/// 根据菜单项顺序计算切换方向：向下切换返回正值（内容从下方上滑），向上切换返回负值（内容从上方下滑）
fn page_direction(from: Page, to: Page, pages: &[Page]) -> f32 {
    let order = pages
        .iter()
        .position(|&p| p == from)
        .zip(pages.iter().position(|&p| p == to))
        .or_else(|| Page::ALL.iter().position(|&p| p == from).zip(Page::ALL.iter().position(|&p| p == to)));
    match order {
        Some((old, new)) if new < old => -1.0,
        _ => 1.0,
    }
}

pub struct MainView {
    page: Page,
    /// 每次切换页面递增，用于触发页面滑动过渡动画
    page_epoch: u64,
    /// 当前切换的起始垂直偏移（正值从下方上滑，负值从上方下滑）
    page_slide_px: f32,
    quitting: bool,
    focus: FocusHandle,
    proxies: Entity<ProxiesPage>,
    profiles: Entity<ProfilesPage>,
    settings: Entity<SettingsPage>,
    /// 只在显示时存在，离开后释放内存和连接的订阅
    home: Option<Entity<HomePage>>,
    /// 同上，日志订阅
    logs: Option<Entity<LogsPage>>,
    /// 同上，连接订阅
    connections: Option<Entity<ConnectionsPage>>,
    /// 同上，每次进入时重新拉取规则
    rules: Option<Entity<RulesPage>>,
    unlock: Option<Entity<UnlockPage>>,
    /// 侧栏显示内存占用时才订阅，窗口关闭后随之释放
    memory: Option<(Option<u64>, Task<()>)>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    pub fn new(page: Page, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.settings, |this, _, cx| {
                this.sync_memory(cx);
                cx.notify();
            }),
            cx.observe(&models.geo, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&models.traffic, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, _, cx| effects::apply_theme(cx)),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let proxies = cx.new(ProxiesPage::new);
        let profiles = cx.new(|cx| ProfilesPage::new(window, cx));
        let settings = cx.new(|cx| SettingsPage::new(window, cx));
        let mut view = Self {
            page,
            page_epoch: 0,
            page_slide_px: 0.0,
            quitting: false,
            focus,
            proxies,
            profiles,
            settings,
            home: None,
            logs: None,
            connections: None,
            rules: None,
            unlock: None,
            memory: None,
            _subscriptions: subscriptions,
        };
        view.set_page(page, cx);
        view.sync_memory(cx);
        view
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn set_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            let pages = sidebar_pages(cx);
            self.page_slide_px = PAGE_SLIDE_PX * page_direction(self.page, page, &pages);
            self.page_epoch = self.page_epoch.wrapping_add(1);
        }
        self.page = page;
        self.proxies.update(cx, |proxies, cx| proxies.set_visible(page == Page::Proxies, cx));
        if page != Page::Home {
            self.home = None;
        }
        if page != Page::Logs {
            self.logs = None;
        }
        if page != Page::Connections {
            self.connections = None;
        }
        if page != Page::Rules {
            self.rules = None;
        }
        if page != Page::Tests {
            self.unlock = None;
        }
        if page != Page::Settings {
            hotkeys::stop_recording(cx);
        }
        cx.notify();
    }

    fn sync_memory(&mut self, cx: &mut Context<Self>) {
        let ui = &models::settings(cx).ui;
        let wanted = ui.show_memory && !ui.sidebar_collapsed;
        if wanted == self.memory.is_some() {
            return;
        }
        if !wanted {
            self.memory = None;
            return;
        }
        let mut memory = app::core(cx).streams().memory();
        let task = cx.spawn(async move |this, cx| {
            loop {
                let value = memory.borrow_and_update().inuse;
                let updated = this.update(cx, |this, cx| {
                    if let Some((shown, _)) = &mut this.memory
                        && *shown != Some(value)
                    {
                        *shown = Some(value);
                        cx.notify();
                    }
                });
                if updated.is_err() || memory.changed().await.is_err() {
                    break;
                }
            }
        });
        self.memory = Some((None, task));
    }

    /// 退出期间盖住窗口，防止继续操作
    pub fn set_quitting(&mut self, cx: &mut Context<Self>) {
        self.quitting = true;
        cx.notify();
    }

    fn render_sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = models::settings(cx).ui.sidebar_collapsed;
        let pages = sidebar_pages(cx);
        let selection = pages.iter().position(|&page| page == self.page).map(|index| {
            let motion = transition_with_status(
                "nav-selection",
                index as f32,
                Transition::new(PAGE_TRANSITION_DURATION).ease(ease_out_cubic),
                window,
                cx,
            );
            (motion.value, motion.status == MotionStatus::Running)
        });
        let sliding = selection.is_some_and(|(_, running)| running);
        let items = pages.into_iter().map(|page| {
            SidebarMenuItem::new(page_title(page))
                .icon(Icon::from(page_icon(page)))
                .active(self.page == page && !sliding)
                .min_h(rems(NAV_ROW_REM))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.set_page(page, cx)))
        });
        let menu = SidebarMenu::new().gap(rems(NAV_GAP_REM)).children(items);
        Sidebar::new("nav").collapsed(collapsed).child(NavMenu { menu, selection }).footer(
            v_flex().w_full().gap_2().when(!collapsed, |this| this.child(self.render_status(cx))).child(
                SidebarToggleButton::new().collapsed(collapsed).on_click(move |_, _, cx| {
                    models::update_settings(cx, Timing::Immediate, move |s: &mut AppSettings| {
                        s.ui.sidebar_collapsed = !collapsed;
                    });
                }),
            ),
        )
    }

    /// 内核状态、实时速率和内存占用
    fn render_status(&self, cx: &App) -> impl IntoElement {
        let models = app::models(cx);
        let run = models.run.read(cx).get();
        let traffic = models.traffic.read(cx).get();
        let theme = cx.theme();
        let (label, color) = common::core_status(&run.core, cx);
        let running = run.core.is_running();
        let memory = self.memory.as_ref().and_then(|(m, _)| *m).filter(|m| running && *m > 0);
        v_flex()
            .w_full()
            .gap_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .gap_2()
                    .child(common::core_indicator(&run.core, color, cx))
                    .child(label)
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
            .when_some(memory, |this, memory| {
                this.child(h_flex().gap_1().child(Icon::from(Lucide::MemoryStick).xsmall()).child(fmt::bytes(memory)))
            })
    }

    fn render_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Home => {
                self.home.get_or_insert_with(|| cx.new(|cx| HomePage::new(window, cx))).clone().into_any_element()
            }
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
            Page::Tests => {
                self.unlock.get_or_insert_with(|| cx.new(|cx| UnlockPage::new(window, cx))).clone().into_any_element()
            }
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
            .child(h_flex().gap_3().child(common::spinner()).child(SharedString::from(t!("quitting"))))
            .with_animation(
                "quitting-overlay",
                Animation::new(Duration::from_millis(150)).with_easing(ease_out_cubic),
                |this, delta| this.opacity(delta),
            )
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.page {
            Page::Settings => page_title(Page::Settings),
            page => SharedString::from(format!("{} — {}", cm_platform::APP_NAME, page_title(page))),
        };
        let page = self.render_page(window, cx);
        let slide_px = self.page_slide_px;
        let page_body = if self.page_epoch == 0 {
            div().flex_1().min_w_0().h_full().overflow_hidden().child(page).into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .child(div().size_full().relative().child(page).with_animation(
                    ElementId::NamedInteger("page-transition".into(), self.page_epoch),
                    Animation::new(PAGE_TRANSITION_DURATION).with_easing(ease_out_cubic),
                    move |this, delta| this.opacity(0.25 + 0.75 * delta).top(px(slide_px * (1.0 - delta))),
                ))
                .into_any_element()
        };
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
            .child(h_flex().flex_1().min_h_0().w_full().child(self.render_sidebar(window, cx)).child(page_body))
            .when(self.quitting, |this| this.child(self.render_quitting(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_direction_follows_menu_order() {
        let default = &Page::ALL;
        assert_eq!(page_direction(Page::Home, Page::Proxies, default), 1.0);
        assert_eq!(page_direction(Page::Settings, Page::Home, default), -1.0);

        let custom = [Page::Settings, Page::Proxies, Page::Home];
        assert_eq!(page_direction(Page::Settings, Page::Home, &custom), 1.0);
        assert_eq!(page_direction(Page::Home, Page::Settings, &custom), -1.0);

        // 页面不在当前侧栏菜单中时，回退到默认顺序
        assert_eq!(page_direction(Page::Logs, Page::Rules, &custom), -1.0);
        assert_eq!(page_direction(Page::Rules, Page::Logs, &custom), 1.0);
    }
}
