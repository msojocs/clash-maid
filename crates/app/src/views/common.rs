//! 几个页面共用的小部件

use cg_core::core::manager::CoreState;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _};
use rust_i18n::t;

use crate::app::{self, notify};

pub fn centered(content: impl IntoElement) -> impl IntoElement {
    v_flex().size_full().items_center().justify_center().child(content)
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
                        .on_click(|_, _, cx| app::start_core(cx)),
                ),
            ),
    )
}
