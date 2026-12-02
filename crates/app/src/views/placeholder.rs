//! 还没有实现的页面

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::{Icon, v_flex};
use gpui_kit::{App, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _, Window};
use rust_i18n::t;

#[derive(IntoElement)]
pub struct Placeholder {
    title: SharedString,
    icon: Lucide,
}

impl Placeholder {
    pub fn new(title: SharedString, icon: Lucide) -> Self {
        Self { title, icon }
    }
}

impl RenderOnce for Placeholder {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        v_flex().size_full().items_center().justify_center().child(
            Empty::new().header(
                EmptyHeader::new()
                    .media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::from(self.icon)))
                    .title(EmptyTitle::new().child(format!("{} · {}", self.title, t!("placeholder.title"))))
                    .description(EmptyDescription::new().child(SharedString::from(t!("placeholder.desc")))),
            ),
        )
    }
}
