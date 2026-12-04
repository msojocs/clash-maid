//! 解锁测试页（docs/06-ui.md §4）：经内核代理端口检测主流流媒体与 AI 服务的区域解锁状态。

use cg_core::core::manager::CoreState;
use cg_core::unlock::{UnlockResult, UnlockService, UnlockStatus};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use jiff::Timestamp;
use rust_i18n::t;

use super::common::{auto_columns, spinner};
use crate::{app, fmt};

const CARD_MIN_WIDTH: f32 = 260.;
const MAX_COLUMNS: u16 = 3;

/// 内核在运行时才发起检测
fn check_one(service: UnlockService, cx: &mut App) {
    let models = app::models(cx).clone();
    if models.run.read(cx).get().core.is_running() {
        models.unlock.update(cx, |unlock, cx| unlock.check(service, cx));
    }
}

fn check_all(cx: &mut App) {
    let models = app::models(cx).clone();
    if models.run.read(cx).get().core.is_running() {
        models.unlock.update(cx, |unlock, cx| unlock.check_all(cx));
    }
}

fn service_name(service: UnlockService) -> SharedString {
    match service {
        UnlockService::BilibiliMainland => t!("tests.service.bilibili_mainland").into(),
        UnlockService::BilibiliHkMoTw => t!("tests.service.bilibili_hkmotw").into(),
        UnlockService::Antigravity => "Antigravity".into(),
        UnlockService::BahamutAnime => "Bahamut Anime".into(),
        UnlockService::ChatGptWeb => "ChatGPT Web".into(),
        UnlockService::Claude => "Claude".into(),
        UnlockService::DisneyPlus => "Disney+".into(),
        UnlockService::Gemini => "Gemini".into(),
        UnlockService::MuseAi => "Muse AI".into(),
        UnlockService::Netflix => "Netflix".into(),
        UnlockService::PrimeVideo => "Prime Video".into(),
        UnlockService::Spotify => "Spotify".into(),
        UnlockService::TikTok => "TikTok".into(),
        UnlockService::YouTubePremium => "YouTube Premium".into(),
    }
}

fn with_region(label: impl Into<String>, region: Option<&str>) -> SharedString {
    let label = label.into();
    match region.filter(|r| !r.is_empty()) {
        Some(region) => format!("{label} ({region})").into(),
        None => label.into(),
    }
}

pub struct UnlockPage {
    _subscriptions: Vec<Subscription>,
}

impl UnlockPage {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.unlock, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
        ];
        Self { _subscriptions: subscriptions }
    }

    fn render_header(&self, core: &CoreState, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let running = core.is_running();
        let testing = app::models(cx).unlock.read(cx).is_testing_all();
        let busy = matches!(core, CoreState::Starting { .. } | CoreState::Stopping);
        let note = if running {
            div().text_color(theme.muted_foreground).child(SharedString::from(t!("tests.unlock_desc")))
        } else {
            div().text_color(theme.warning).child(SharedString::from(t!("core.not_running")))
        };
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_3()
                    .child(div().text_base().font_semibold().child(SharedString::from(t!("tests.unlock_title"))))
                    .child(note.flex_1().min_w_0().truncate().text_sm()),
            )
            .when(!running, |this| {
                this.child(
                    Button::new("start-core")
                        .small()
                        .ghost()
                        .icon(Icon::from(Lucide::Play))
                        .label(SharedString::from(t!("core.start")))
                        .loading(busy)
                        .disabled(busy)
                        .when(!busy, |this| this.cursor_pointer())
                        .on_click(|_, _, cx| app::start_core(cx)),
                )
            })
            .child(
                Button::new("test-all")
                    .small()
                    .primary()
                    .icon(Icon::from(Lucide::RefreshCw))
                    .loading_icon(Icon::from(Lucide::RefreshCw))
                    .label(SharedString::from(t!("tests.test_all")))
                    .loading(testing)
                    .disabled(!running || testing)
                    .when(running && !testing, |this| this.cursor_pointer())
                    .on_click(|_, _, cx| check_all(cx)),
            )
    }
}

impl Render for UnlockPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let run = app::models(cx).run.read(cx).get().clone();
        let running = run.core.is_running();
        let columns = auto_columns(CARD_MIN_WIDTH, MAX_COLUMNS, window, cx);
        let cards = UnlockService::ALL.into_iter().enumerate().map(|(ix, service)| render_card(ix, service, running, cx));
        let body = div()
            .id("unlock-services")
            .size_full()
            .p_4()
            .overflow_y_scrollbar()
            .child(div().grid().grid_cols(columns).gap_3().children(cards));
        v_flex()
            .size_full()
            .child(self.render_header(&run.core, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

fn render_card(ix: usize, service: UnlockService, running: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let result = app::models(cx).unlock.read(cx).result(service).cloned();
    let testing = result.as_ref().is_some_and(|r| r.status == UnlockStatus::Testing);
    let checked_time = result
        .as_ref()
        .and_then(|r| r.checked_at)
        .and_then(|t| Timestamp::try_from(t).ok())
        .map(|ts| fmt::local_time(ts, "%H:%M:%S"))
        .unwrap_or_else(|| "--:--".into());

    v_flex()
        .id(("unlock-card", ix))
        .p_3()
        .gap_3()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .when(running && !testing, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .on_click(move |_, _, cx| check_one(service, cx))
        })
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .justify_between()
                .child(div().flex_1().min_w_0().truncate().font_semibold().child(service_name(service)))
                .child(
                    div().id(("unlock-refresh-wrap", ix)).on_click(|_, _, cx| cx.stop_propagation()).child(
                        Button::new(("unlock-refresh", ix))
                            .xsmall()
                            .ghost()
                            .icon(Icon::from(Lucide::RefreshCw))
                            .loading_icon(Icon::from(Lucide::RefreshCw))
                            .loading(testing)
                            .disabled(!running || testing)
                            .when(running && !testing, |this| this.cursor_pointer())
                            .on_click(move |_, _, cx| check_one(service, cx)),
                    ),
                ),
        )
        .child(h_flex().items_center().child(render_status(ix, result.as_ref(), cx)))
        .child(
            h_flex()
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .justify_end()
                .child(div().text_xs().text_color(theme.muted_foreground).child(checked_time)),
        )
}

fn render_status(ix: usize, result: Option<&UnlockResult>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (icon, label, fg, border, bg, detail): (AnyElement, SharedString, Hsla, Hsla, Hsla, Option<SharedString>) =
        match result.map(|r| &r.status) {
            None => (
                Icon::from(Lucide::CircleEllipsis).xsmall().text_color(theme.muted_foreground).into_any_element(),
                t!("tests.status.pending").into(),
                theme.muted_foreground,
                theme.border,
                theme.secondary.opacity(0.4),
                None,
            ),
            Some(UnlockStatus::Testing) => (
                spinner().xsmall().into_any_element(),
                t!("tests.status.testing").into(),
                theme.muted_foreground,
                theme.border,
                theme.secondary.opacity(0.4),
                None,
            ),
            Some(UnlockStatus::Supported { region }) => (
                Icon::from(Lucide::CircleCheck).xsmall().text_color(theme.success).into_any_element(),
                with_region(t!("tests.status.supported"), region.as_deref()),
                theme.success,
                theme.success.opacity(0.4),
                theme.success.opacity(0.1),
                None,
            ),
            Some(UnlockStatus::OriginalsOnly { region }) => (
                Icon::from(Lucide::CircleAlert).xsmall().text_color(theme.info).into_any_element(),
                with_region(t!("tests.status.originals_only"), region.as_deref()),
                theme.info,
                theme.info.opacity(0.4),
                theme.info.opacity(0.1),
                None,
            ),
            Some(UnlockStatus::Unsupported { region }) => (
                Icon::from(Lucide::CircleX).xsmall().text_color(theme.danger).into_any_element(),
                with_region(t!("tests.status.unsupported"), region.as_deref()),
                theme.danger,
                theme.danger.opacity(0.4),
                theme.danger.opacity(0.1),
                None,
            ),
            Some(UnlockStatus::Risky { region }) => (
                Icon::from(Lucide::TriangleAlert).xsmall().text_color(theme.warning).into_any_element(),
                with_region(t!("tests.status.risky"), region.as_deref()),
                theme.warning,
                theme.warning.opacity(0.4),
                theme.warning.opacity(0.1),
                None,
            ),
            Some(UnlockStatus::Timeout) => (
                Icon::from(Lucide::Clock).xsmall().text_color(theme.warning).into_any_element(),
                t!("tests.status.timeout").into(),
                theme.warning,
                theme.warning.opacity(0.4),
                theme.warning.opacity(0.1),
                None,
            ),
            Some(UnlockStatus::Failed(reason)) => (
                Icon::from(Lucide::CircleX).xsmall().text_color(theme.danger).into_any_element(),
                t!("tests.status.failed").into(),
                theme.danger,
                theme.danger.opacity(0.4),
                theme.danger.opacity(0.1),
                (!reason.is_empty()).then(|| SharedString::from(reason.clone())),
            ),
        };

    h_flex()
        .id(("unlock-status", ix))
        .px_2()
        .py_0p5()
        .gap_1()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .child(icon)
        .child(label)
        .when_some(detail, |this, reason| {
            this.tooltip(move |window, cx| Tooltip::new(reason.clone()).build(window, cx))
        })
}
