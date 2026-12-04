//! 几个页面共用的小部件

use std::rc::Rc;

use cg_core::core::manager::CoreState;
use cg_core::geo::GeoProgress;
use cg_core::proxies::DelayState;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div,
};
use rust_i18n::t;

use crate::app::{self, notify};
use crate::fmt::{self, DelayGrade};
use crate::models;

/// 侧栏展开、收起时的宽度，用来估算内容区宽度
const SIDEBAR_WIDTH: (f32, f32) = (255.0, 48.0);

pub fn centered(content: impl IntoElement) -> impl IntoElement {
    v_flex().size_full().items_center().justify_center().child(content)
}

/// 统一的加载转圈图标：圆弧轮廓配线性匀速旋转，小尺寸下也清晰可辨
pub fn spinner() -> Spinner {
    Spinner::new().icon(Icon::from(Lucide::LoaderCircle)).ease(gpui_kit::linear)
}

pub fn icon_media(icon: Lucide) -> EmptyMedia {
    EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::from(icon))
}

/// 居中的空状态：图标、标题，可选的说明
pub fn empty(icon: Lucide, title: impl Into<SharedString>, description: Option<SharedString>) -> impl IntoElement {
    centered(
        Empty::new().header(
            EmptyHeader::new()
                .media(icon_media(icon))
                .title(EmptyTitle::new().child(title.into()))
                .when_some(description, |this, d| this.description(EmptyDescription::new().child(d))),
        ),
    )
}

/// 内核状态的文字和指示点的颜色
pub fn core_status(core: &CoreState, cx: &App) -> (SharedString, Hsla) {
    let theme = cx.theme();
    // 启动内核前先下载 geo 数据
    if !core.is_running()
        && let GeoProgress::Downloading { index, count, .. } = crate::app::models(cx).geo.read(cx).progress()
    {
        return (t!("core.downloading_geo", index = index + 1, count = count).into(), theme.warning);
    }
    let (key, color) = match core {
        CoreState::Stopped => ("core.stopped", theme.muted_foreground),
        CoreState::Starting { .. } => ("core.starting", theme.warning),
        CoreState::Running { .. } => ("core.running", theme.success),
        CoreState::Reloading { .. } => ("core.reloading", theme.warning),
        CoreState::Stopping => ("core.stopping", theme.warning),
        CoreState::Crashed { .. } => ("core.crashed", theme.danger),
        CoreState::Failed { .. } => ("core.failed", theme.danger),
    };
    (t!(key).into(), color)
}

/// 内核处于过渡加载状态（启动、重载、停止，或启动前下载 geo 数据）
pub fn core_busy(core: &CoreState, cx: &App) -> bool {
    if !core.is_running()
        && matches!(crate::app::models(cx).geo.read(cx).progress(), GeoProgress::Downloading { .. })
    {
        return true;
    }
    matches!(core, CoreState::Starting { .. } | CoreState::Reloading { .. } | CoreState::Stopping)
}

/// 内核状态指示器：过渡加载时显示旋转图标，其余状态显示彩色圆点
pub fn core_indicator(core: &CoreState, color: Hsla, cx: &App) -> AnyElement {
    if core_busy(core, cx) {
        spinner().xsmall().color(color).into_any_element()
    } else {
        div().size_2().rounded_full().bg(color).into_any_element()
    }
}

/// 内核没有运行时的提示和启动按钮
pub fn not_running(core: &CoreState) -> impl IntoElement {
    let detail = match core {
        CoreState::Failed { error, .. } | CoreState::Crashed { error, .. } => {
            format!("{}: {}", notify::error_title(error), error.detail)
        }
        _ => t!("core.not_running_desc").into_owned(),
    };
    let busy = matches!(core, CoreState::Starting { .. } | CoreState::Stopping);
    centered(
        Empty::new()
            .header(
                EmptyHeader::new()
                    .media(icon_media(Lucide::Cpu))
                    .title(EmptyTitle::new().child(SharedString::from(t!("core.not_running"))))
                    .description(EmptyDescription::new().child(detail)),
            )
            .content(
                EmptyContent::new().child(
                    Button::new("start-core")
                        .primary()
                        .icon(Icon::from(Lucide::Play))
                        .label(SharedString::from(t!("core.start")))
                        .loading(busy)
                        .disabled(busy)
                        .when(!busy, |this| this.cursor_pointer())
                        .on_click(|_, _, cx| app::start_core(cx)),
                ),
            ),
    )
}

/// 菜单项打开对话框：等到下一帧，菜单（包括下拉菜单的弹层）关闭、焦点回到原处后再打开，
/// 对话框关闭时才能把焦点还回去
pub fn opens_dialog(
    open: impl Fn(&mut Window, &mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let open = Rc::new(open);
    move |_, window, _| {
        let open = open.clone();
        window.on_next_frame(move |window, cx| open(window, cx));
    }
}

/// 按窗口宽度放得下的卡片列数，每列至少 `min_width`
pub fn auto_columns(min_width: f32, max: u16, window: &Window, cx: &App) -> u16 {
    let sidebar = if models::settings(cx).ui.sidebar_collapsed { SIDEBAR_WIDTH.1 } else { SIDEBAR_WIDTH.0 };
    let width: f32 = window.viewport_size().width.into();
    // 两边的内边距和卡片的边框
    let content = (width - sidebar - 64.0).max(min_width);
    ((content / min_width) as u16).clamp(1, max)
}

/// 延迟徽标：还没测过是闪电图标，测试中转圈，失败的原因放在提示里。点击时调用 `on_click`，不冒泡到外面
pub fn delay_badge(
    id: impl Into<ElementId>,
    delay: Option<&DelayState>,
    cx: &App,
    on_click: impl Fn(&mut App) + 'static,
) -> Stateful<Div> {
    let theme = cx.theme();
    let content = match delay {
        Some(DelayState::Testing) => spinner().xsmall().into_any_element(),
        Some(state) => {
            div().text_color(delay_color(state, cx)).child(fmt::delay(state).unwrap_or_default()).into_any_element()
        }
        None => Icon::from(Lucide::Zap).xsmall().text_color(theme.muted_foreground).into_any_element(),
    };
    let reason = match delay {
        Some(DelayState::Failed(reason)) if !reason.is_empty() => Some(SharedString::from(reason.clone())),
        _ => None,
    };
    div()
        .id(id)
        .px_1()
        .rounded(theme.radius)
        .cursor_pointer()
        .hover(|style| style.bg(theme.secondary))
        .child(content)
        .when_some(reason, |this, reason| {
            this.tooltip(move |window, cx| Tooltip::new(reason.clone()).build(window, cx))
        })
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            on_click(cx);
        })
}

pub fn delay_color(state: &DelayState, cx: &App) -> Hsla {
    let theme = cx.theme();
    match fmt::delay_grade(state) {
        DelayGrade::Good => theme.success,
        DelayGrade::Fair => theme.warning,
        DelayGrade::Poor | DelayGrade::Bad => theme.danger,
    }
}
