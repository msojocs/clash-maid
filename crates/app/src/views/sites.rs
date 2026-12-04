//! 测试页（docs/06-ui.md §4）：经内核测试常用网站能否访问、要多久。网站列表在设置里，可以增删、编辑。
//! 图标用名字的首字母，不使用各网站的商标。

use std::cell::Cell;

use cg_config::AppSettings;
use cg_config::settings::{TestSite, UiSettings};
use cg_core::core::manager::CoreState;
use cg_core::settings::Timing;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::avatar::Avatar;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::empty::{Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyTitle};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    px,
};
use rust_i18n::t;
use url::Url;

use super::common::{auto_columns, centered, delay_badge, icon_media, opens_dialog};
use crate::{app, models};

const CARD_MIN_WIDTH: f32 = 260.;
const MAX_COLUMNS: u16 = 4;
const DIALOG_WIDTH: f32 = 440.;

/// 内核在运行时才发起测试
fn test(url: String, cx: &mut App) {
    let models = app::models(cx).clone();
    if models.run.read(cx).get().core.is_running() {
        models.sites.update(cx, |sites, cx| sites.test(url, cx));
    }
}

fn test_all(cx: &mut App) {
    for site in models::settings(cx).ui.test_sites.iter() {
        test(site.url.clone(), cx);
    }
}

/// 把整个列表设成新值，这样修改可以重复应用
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
fn parse_url(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let text = if text.contains("://") { text.to_owned() } else { format!("https://{text}") };
    let url = Url::parse(&text).ok()?;
    let host = url.host_str().filter(|h| !h.is_empty())?.to_owned();
    matches!(url.scheme(), "http" | "https").then_some((text, host))
}

fn host(url: &str) -> String {
    Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| url.to_owned())
}

pub struct SitesPage {
    _subscriptions: Vec<Subscription>,
}

impl SitesPage {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let subscriptions = vec![
            cx.observe(&models.sites, |_, _, cx| cx.notify()),
            cx.observe(&models.settings, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
        ];
        Self { _subscriptions: subscriptions }
    }

    fn render_header(&self, core: &CoreState, count: usize, is_default: bool, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let running = core.is_running();
        let testing = app::models(cx).sites.read(cx).is_testing();
        let busy = matches!(core, CoreState::Starting { .. } | CoreState::Stopping);
        let note = if running {
            div().text_color(theme.muted_foreground).child(SharedString::from(t!("tests.desc")))
        } else {
            div().text_color(theme.warning).child(SharedString::from(t!("core.not_running")))
        };
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(note.flex_1().min_w_0().truncate().text_sm())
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
            .when(count > 0 && !is_default, |this| {
                this.child(
                    Button::new("restore-default-sites")
                        .small()
                        .ghost()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Undo2))
                        .label(SharedString::from(t!("tests.restore_defaults")))
                        .on_click(|_, _, cx| save_sites(UiSettings::default().test_sites, cx)),
                )
            })
            .child(
                Button::new("add-site")
                    .small()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::Plus))
                    .label(SharedString::from(t!("tests.add_site")))
                    .on_click(|_, window, cx| open_dialog(None, window, cx)),
            )
            .child(
                Button::new("test-all")
                    .small()
                    .primary()
                    .icon(Icon::from(Lucide::Zap))
                    .label(SharedString::from(t!("tests.test_all")))
                    .loading(testing)
                    .disabled(!running || count == 0 || testing)
                    .when(running && count > 0 && !testing, |this| this.cursor_pointer())
                    .on_click(|_, _, cx| test_all(cx)),
            )
    }
}

impl Render for SitesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sites = models::settings(cx).ui.test_sites.clone();
        let is_default = sites == UiSettings::default().test_sites;
        let run = app::models(cx).run.read(cx).get().clone();
        let body = if sites.is_empty() {
            render_empty().into_any_element()
        } else {
            let columns = auto_columns(CARD_MIN_WIDTH, MAX_COLUMNS, window, cx);
            let cards = sites.iter().enumerate().map(|(ix, site)| render_site(ix, site, cx));
            div()
                .id("sites")
                .size_full()
                .p_4()
                .overflow_y_scrollbar()
                .child(div().grid().grid_cols(columns).gap_3().children(cards))
                .into_any_element()
        };
        v_flex()
            .size_full()
            .child(self.render_header(&run.core, sites.len(), is_default, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// 点击卡片或徽标测试这个网站
fn render_site(ix: usize, site: &TestSite, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let result = app::models(cx).sites.read(cx).result(&site.url);
    let url = site.url.clone();
    let badge_url = url.clone();
    let menu_site = site.clone();
    h_flex()
        .id(("site", ix))
        .p_3()
        .gap_3()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .hover(|style| style.bg(theme.list_hover))
        .on_click(move |_, _, cx| test(url.clone(), cx))
        .child(Avatar::new().name(site.name.clone()))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().truncate().font_semibold().child(site.name.clone()))
                .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(host(&site.url))),
        )
        .child(delay_badge(("delay", ix), result, cx, move |cx| test(badge_url.clone(), cx)).text_sm())
        .child(
            // 菜单按钮的点击不算点击卡片
            div().id(("menu", ix)).on_click(|_, _, cx| cx.stop_propagation()).child(
                Button::new(("site-menu", ix))
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::EllipsisVertical))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let (edit, remove) = (menu_site.clone(), menu_site.clone());
                        menu.item(
                            PopupMenuItem::new(SharedString::from(t!("common.edit")))
                                .icon(Icon::from(Lucide::SquarePen))
                                .on_click(opens_dialog(move |window, cx| open_dialog(Some(edit.clone()), window, cx))),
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

fn render_empty() -> impl IntoElement {
    centered(
        Empty::new()
            .header(
                EmptyHeader::new()
                    .media(icon_media(Lucide::Gauge))
                    .title(EmptyTitle::new().child(SharedString::from(t!("tests.empty"))))
                    .description(EmptyDescription::new().child(SharedString::from(t!("tests.empty_desc")))),
            )
            .content(
                EmptyContent::new().child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("restore-sites")
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::Undo2))
                                .label(SharedString::from(t!("tests.restore_defaults")))
                                .on_click(|_, _, cx| save_sites(UiSettings::default().test_sites, cx)),
                        )
                        .child(
                            Button::new("add-first-site")
                                .primary()
                                .cursor_pointer()
                                .icon(Icon::from(Lucide::Plus))
                                .label(SharedString::from(t!("tests.add_site")))
                                .on_click(|_, window, cx| open_dialog(None, window, cx)),
                        ),
                ),
            ),
    )
}

/// 添加网站，或者编辑 `original` 这一项
fn open_dialog(original: Option<TestSite>, window: &mut Window, cx: &mut App) {
    let title = SharedString::from(if original.is_some() { t!("tests.edit_site") } else { t!("tests.add_site") });
    let view = cx.new(|cx| SiteDialog::new(original, window, cx));
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            view.read(cx).name.focus_handle(cx).focus(window, cx);
        }
        let view_ok = view.clone();
        dialog
            .title(title.clone())
            .w(px(DIALOG_WIDTH))
            .overlay_closable(false)
            // 输入框里按回车也是保存，地址无效时不关闭
            .on_ok(move |_, _, cx| view_ok.update(cx, |view, cx| view.save(cx)))
            .child(view.clone())
    });
}

struct SiteDialog {
    name: Entity<InputState>,
    url: Entity<InputState>,
    original: Option<TestSite>,
    error: Option<SharedString>,
}

impl SiteDialog {
    fn new(original: Option<TestSite>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (name, url) = original.as_ref().map(|s| (s.name.clone(), s.url.clone())).unwrap_or_default();
        let name =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("tests.name_placeholder")).default_value(name));
        let url = cx.new(|cx| InputState::new(window, cx).placeholder(t!("tests.url_placeholder")).default_value(url));
        Self { name, url, original, error: None }
    }

    /// 地址有效时保存，返回 true
    fn save(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((url, host)) = parse_url(&self.url.read(cx).value()) else {
            self.error = Some(t!("tests.invalid_url").into());
            cx.notify();
            return false;
        };
        let name = self.name.read(cx).value().trim().to_owned();
        let site = TestSite { name: if name.is_empty() { host } else { name }, url };
        let mut sites = models::settings(cx).ui.test_sites.clone();
        // 编辑的那一项已经被删掉的话，当作新的添加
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
                    .child(Field::new().label(SharedString::from(t!("tests.name"))).child(Input::new(&self.name)))
                    .child(Field::new().label(SharedString::from(t!("tests.url"))).child(Input::new(&self.url))),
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
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save")
                            .primary()
                            .cursor_pointer()
                            .label(SharedString::from(t!("common.save")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.save(cx) {
                                    window.close_dialog(cx);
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
    fn urls() {
        let parsed = |text| parse_url(text).map(|(url, host)| format!("{url} {host}"));
        assert_eq!(parsed(" github.com "), Some("https://github.com github.com".into()));
        assert_eq!(parsed("http://127.0.0.1:8080/x"), Some("http://127.0.0.1:8080/x 127.0.0.1".into()));
        for bad in ["", "   ", "ftp://example.com", "https://", "a b"] {
            assert_eq!(parsed(bad), None, "{bad:?}");
        }
        assert_eq!(host("https://www.wikipedia.org/wiki"), "www.wikipedia.org");
        assert_eq!(host("not a url"), "not a url");
    }
}
