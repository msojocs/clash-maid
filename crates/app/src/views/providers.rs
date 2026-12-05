//! 代理页的代理集视图：来源、节点数、订阅用量，立即更新与健康检查（docs/05-profiles.md §5）。
//! 代理集由 mihomo 按 `interval` 自行更新，这里只展示并提供手动入口。

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use cm_mihomo::ProxyProvider;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Window, div,
};
use rust_i18n::t;

use crate::app::{self, notify};
use crate::fmt;

pub struct ProvidersPanel {
    /// 代理集名 → 正在进行的操作；同一个代理集同时只做一件事
    busy: HashMap<String, Op>,
    /// 由“更新全部”发起、尚未完成的代理集；单独更新某一项时不计入
    updating_all_pending: HashSet<String>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Update,
    Check,
}

impl ProvidersPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let proxies = app::models(cx).proxies.clone();
        Self {
            busy: HashMap::new(),
            updating_all_pending: HashSet::new(),
            _subscriptions: vec![cx.observe(&proxies, |_, _, cx| cx.notify())],
        }
    }

    /// “更新全部”正在进行；单独更新单个代理集时返回 false
    pub fn updating_all(&self) -> bool {
        !self.updating_all_pending.is_empty()
    }

    pub fn update_all(&mut self, cx: &mut Context<Self>) {
        let view = app::models(cx).proxies.read(cx).get().clone();
        for provider in view.providers.iter().filter(|p| updatable(p)) {
            if self.busy.get(&provider.name) != Some(&Op::Check) {
                self.updating_all_pending.insert(provider.name.clone());
            }
            self.run(&provider.name, Op::Update, cx);
        }
        cx.notify();
    }

    fn run(&mut self, name: &str, op: Op, cx: &mut Context<Self>) {
        if self.busy.contains_key(name) {
            return;
        }
        let core = app::core(cx);
        let task = match op {
            Op::Update => core.proxies().update_provider(name),
            Op::Check => core.proxies().healthcheck_provider(name),
        };
        self.busy.insert(name.to_owned(), op);
        let name = name.to_owned();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&name);
                this.updating_all_pending.remove(&name);
                cx.notify();
                if let Err(e) = result {
                    notify::core_error(&e, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn render_card(&self, ix: usize, provider: &ProxyProvider, now: SystemTime, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let busy = self.busy.get(&provider.name).copied();

        let title = h_flex()
            .gap_2()
            .child(Icon::from(Lucide::Package).small().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().truncate().font_semibold().child(provider.name.clone()))
            .child(Tag::secondary().small().outline().child(provider.vehicle_type.clone()));

        let usage = provider.subscription_info.filter(|u| u.total > 0 || u.expire > 0).map(|usage| {
            let used = usage.upload.saturating_add(usage.download);
            let percent = if usage.total > 0 { used as f32 / usage.total as f32 * 100.0 } else { 0.0 };
            v_flex()
                .gap_1()
                .when(usage.total > 0, |this| {
                    this.child(Progress::new(("usage", ix)).xsmall().value(percent)).child(SharedString::from(t!(
                        "profiles.usage",
                        used = fmt::bytes(used),
                        total = fmt::bytes(usage.total)
                    )))
                })
                .when_some(u64::try_from(usage.expire).ok().filter(|e| *e > 0), |this, expire| {
                    this.child(SharedString::from(t!("profiles.expires", date = fmt::date(expire))))
                })
        });

        let updated = provider
            .updated_at
            .and_then(|at| SystemTime::try_from(at).ok())
            .map(|at| SharedString::from(t!("profiles.updated_ago", ago = fmt::ago(at, now))));

        let name = provider.name.clone();
        let actions = h_flex()
            .gap_1()
            .child(
                Button::new(("check", ix))
                    .xsmall()
                    .ghost()
                    .icon(Icon::from(Lucide::HeartPulse))
                    .tooltip(SharedString::from(t!("providers.healthcheck")))
                    .loading(busy == Some(Op::Check))
                    .disabled(busy.is_some())
                    .when(busy.is_none(), |this| this.cursor_pointer())
                    .on_click(cx.listener({
                        let name = name.clone();
                        move |this, _, _, cx| this.run(&name, Op::Check, cx)
                    })),
            )
            .when(updatable(provider), |this| {
                this.child(
                    Button::new(("update", ix))
                        .xsmall()
                        .ghost()
                        .icon(Icon::from(Lucide::RefreshCw))
                        .loading_icon(Icon::from(Lucide::RefreshCw))
                        .tooltip(SharedString::from(t!("providers.update")))
                        .loading(busy == Some(Op::Update))
                        .disabled(busy.is_some())
                        .when(busy.is_none(), |this| this.cursor_pointer())
                        .on_click(cx.listener(move |this, _, _, cx| this.run(&name, Op::Update, cx))),
                )
            });

        v_flex()
            .id(("provider", ix))
            .p_3()
            .gap_2()
            .min_w_0()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .child(title)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(t!("proxies.nodes", n = provider.proxies.len()))),
            )
            .when_some(usage, |this, usage| this.child(div().text_xs().text_color(theme.muted_foreground).child(usage)))
            .child(
                h_flex()
                    .justify_between()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().min_w_0().truncate().children(updated))
                    .child(actions),
            )
            .into_any_element()
    }
}

impl Render for ProvidersPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = app::models(cx).proxies.read(cx).get().clone();
        if view.providers.is_empty() {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(Icon::from(Lucide::Package)),
                            )
                            .title(EmptyTitle::new().child(SharedString::from(t!("providers.empty")))),
                    ),
                )
                .into_any_element();
        }
        let now = SystemTime::now();
        let cards: Vec<AnyElement> =
            view.providers.iter().enumerate().map(|(ix, p)| self.render_card(ix, p, now, cx)).collect();
        div()
            .id("providers")
            .size_full()
            .p_4()
            .overflow_y_scrollbar()
            .child(div().grid().grid_cols(2).gap_3().children(cards))
            .into_any_element()
    }
}

/// 内联的代理集没有来源可以重新读取
fn updatable(provider: &ProxyProvider) -> bool {
    matches!(provider.vehicle_type.as_str(), "HTTP" | "File")
}
