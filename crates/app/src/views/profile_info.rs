//! 订阅的“编辑信息”对话框（docs/05-profiles.md §8）：名称和描述；远程订阅还有链接和下载选项。

use std::cell::Cell;

use cm_config::Uid;
use cm_config::profile::{ProfileItem, ProfileKind, ProfileOption};
use cm_config::subscription::default_user_agent;
use cm_core::profiles::MetaPatch;
use cm_core::profiles::download::Strategy;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputState, NumberInput};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window, div,
};
use rust_i18n::t;

use super::common::RadialDialog;
use crate::app::{self, notify};

const DIALOG_WIDTH: f32 = 520.;

pub fn open(uid: Uid, window: &mut Window, cx: &mut App) {
    let Some(item) = app::core(cx).profiles().get().find(uid.as_str()).cloned() else {
        return;
    };
    let radial = RadialDialog::new();
    let view = cx.new(|cx| InfoDialog::new(item, radial.clone(), window, cx));
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            view.read(cx).name.focus_handle(cx).focus(window, cx);
        }
        let view_ok = view.clone();
        radial
            .apply(dialog, DIALOG_WIDTH, window, cx)
            .title(SharedString::from(t!("profiles.info.title")))
            .overlay_closable(false)
            // 输入框里按回车也是保存，内容不合法或保存失败时不关闭
            .on_ok(move |_, window, cx| {
                view_ok.update(cx, |view, cx| view.save(window, cx));
                false
            })
            .child(view.clone())
    });
}

/// 表单的内容
#[derive(Clone, Debug)]
struct Values {
    name: String,
    desc: String,
    url: String,
    user_agent: String,
    interval: String,
    timeout: String,
    strategy: Strategy,
    auto_update: bool,
    insecure: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Invalid {
    Name,
    Url,
    Interval,
    Timeout,
}

impl Invalid {
    fn message(self) -> SharedString {
        match self {
            Self::Name => t!("profiles.info.name_required"),
            Self::Url => t!("profiles.invalid_url"),
            Self::Interval => t!("profiles.info.invalid_interval"),
            Self::Timeout => t!("profiles.info.invalid_timeout"),
        }
        .into()
    }
}

impl Values {
    fn of(item: &ProfileItem) -> Self {
        let option = &item.option;
        Self {
            name: item.name.clone(),
            desc: item.desc.clone().unwrap_or_default(),
            url: item.url.clone().unwrap_or_default(),
            user_agent: option.user_agent.clone().unwrap_or_default(),
            interval: option.update_interval.map(|m| m.to_string()).unwrap_or_default(),
            // 0 和没写一样
            timeout: option.timeout_seconds.filter(|s| *s > 0).map(|s| s.to_string()).unwrap_or_default(),
            strategy: strategy(option),
            auto_update: option.allow_auto_update(),
            insecure: option.danger_accept_invalid_certs == Some(true),
        }
    }

    /// 和 `item` 不同的部分
    fn patch(&self, item: &ProfileItem) -> Result<MetaPatch, Invalid> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Invalid::Name);
        }
        let desc = non_empty(&self.desc);
        let mut patch = MetaPatch {
            name: (name != item.name).then(|| name.to_owned()),
            desc: (desc != item.desc).then_some(desc),
            ..Default::default()
        };
        if item.kind != ProfileKind::Remote {
            return Ok(patch);
        }
        let url = self.url.trim();
        if !is_http_url(url) {
            return Err(Invalid::Url);
        }
        if item.url.as_deref() != Some(url) {
            patch.url = Some(url.to_owned());
        }
        let mut option = item.option.clone();
        option.update_interval = number(&self.interval, 0).ok_or(Invalid::Interval)?;
        option.timeout_seconds = number(&self.timeout, 1).ok_or(Invalid::Timeout)?;
        option.user_agent = non_empty(&self.user_agent);
        option.self_proxy = flag(option.self_proxy, false, self.strategy == Strategy::CoreProxy);
        option.with_proxy = flag(option.with_proxy, false, self.strategy == Strategy::SystemProxy);
        option.allow_auto_update = flag(option.allow_auto_update, true, self.auto_update);
        option.danger_accept_invalid_certs = flag(option.danger_accept_invalid_certs, false, self.insecure);
        if option != item.option {
            patch.option = Some(option);
        }
        Ok(patch)
    }
}

/// 下载时先用的方式，与 cm-core 的判断相同
fn strategy(option: &ProfileOption) -> Strategy {
    if option.self_proxy == Some(true) {
        Strategy::CoreProxy
    } else if option.with_proxy == Some(true) {
        Strategy::SystemProxy
    } else {
        Strategy::Direct
    }
}

/// 值没变时保持原来的写法，包括没写
fn flag(old: Option<bool>, default: bool, new: bool) -> Option<bool> {
    if old.unwrap_or(default) == new { old } else { Some(new) }
}

fn non_empty(text: &str) -> Option<String> {
    Some(text.trim()).filter(|t| !t.is_empty()).map(str::to_owned)
}

/// 空表示没写；不是不小于 `min` 的整数时返回 None
fn number(text: &str, min: u64) -> Option<Option<u64>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    text.parse().ok().filter(|n| *n >= min).map(Some)
}

pub fn is_http_url(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn is_noop(patch: &MetaPatch) -> bool {
    patch.name.is_none() && patch.desc.is_none() && patch.url.is_none() && patch.option.is_none()
}

struct InfoDialog {
    item: ProfileItem,
    name: Entity<InputState>,
    desc: Entity<InputState>,
    url: Entity<InputState>,
    user_agent: Entity<InputState>,
    interval: Entity<InputState>,
    timeout: Entity<InputState>,
    strategy: Strategy,
    auto_update: bool,
    insecure: bool,
    error: Option<SharedString>,
    saving: Option<Task<()>>,
    radial: RadialDialog,
}

impl InfoDialog {
    fn new(item: ProfileItem, radial: RadialDialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let values = Values::of(&item);
        let mut input = |value: String, placeholder: String, min: Option<f64>| {
            cx.new(|cx| {
                let state = InputState::new(window, cx).placeholder(placeholder).default_value(value);
                match min {
                    Some(min) => state.step(1.0).min(min),
                    None => state,
                }
            })
        };
        let name = input(values.name, String::new(), None);
        let desc = input(values.desc, String::new(), None);
        let url = input(values.url, t!("profiles.url_placeholder").into_owned(), None);
        let user_agent = input(values.user_agent, default_user_agent(), None);
        let interval = input(values.interval, t!("profiles.info.interval_placeholder").into_owned(), Some(0.));
        let timeout = input(values.timeout, ProfileOption::DEFAULT_TIMEOUT_SECONDS.to_string(), Some(1.));
        Self {
            item,
            name,
            desc,
            url,
            user_agent,
            interval,
            timeout,
            strategy: values.strategy,
            auto_update: values.auto_update,
            insecure: values.insecure,
            error: None,
            saving: None,
            radial,
        }
    }

    fn values(&self, cx: &App) -> Values {
        let text = |state: &Entity<InputState>| state.read(cx).value().to_string();
        Values {
            name: text(&self.name),
            desc: text(&self.desc),
            url: text(&self.url),
            user_agent: text(&self.user_agent),
            interval: text(&self.interval),
            timeout: text(&self.timeout),
            strategy: self.strategy,
            auto_update: self.auto_update,
            insecure: self.insecure,
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        let patch = match self.values(cx).patch(&self.item) {
            Ok(patch) => patch,
            Err(invalid) => {
                self.error = Some(invalid.message());
                cx.notify();
                return;
            }
        };
        if is_noop(&patch) {
            self.radial.close(window, cx);
            return;
        }
        let task = app::core(cx).profiles().patch_meta(self.item.uid.clone(), patch);
        self.error = None;
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = None;
                cx.notify();
                match result {
                    Ok(()) => this.radial.close(window, cx),
                    Err(e) => this.error = Some(format!("{}: {}", notify::error_title(&e), e.detail).into()),
                }
            });
        }));
        cx.notify();
    }

    fn render_download(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let strategies = Strategy::FALLBACK;
        let selected = strategies.iter().position(|s| *s == self.strategy);
        let radios = strategies.iter().enumerate().map(|(ix, strategy)| {
            Radio::new(("profile-strategy", ix)).cursor_pointer().label(SharedString::from(t!(strategy.i18n_key())))
        });
        Form::vertical()
            .small()
            .columns(2)
            .child(
                Field::new()
                    .label(SharedString::from(t!("profiles.info.interval")))
                    .description(SharedString::from(t!("profiles.info.interval_desc")))
                    .child(NumberInput::new(&self.interval).small()),
            )
            .child(
                Field::new()
                    .label(SharedString::from(t!("profiles.info.timeout")))
                    .child(NumberInput::new(&self.timeout).small()),
            )
            .child(
                Field::new()
                    .col_span(2)
                    .label(SharedString::from("User-Agent"))
                    .child(Input::new(&self.user_agent).small().cleanable(true)),
            )
            .child(
                Field::new()
                    .col_span(2)
                    .label(SharedString::from(t!("profiles.info.strategy")))
                    .description(SharedString::from(t!("profiles.info.strategy_desc")))
                    .child(
                        RadioGroup::horizontal("profile-strategy").selected_index(selected).children(radios).on_click(
                            cx.listener(|this, ix: &usize, _, cx| {
                                if let Some(strategy) = Strategy::FALLBACK.get(*ix) {
                                    this.strategy = *strategy;
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .child(
                Field::new().col_span(2).child(
                    Switch::new("profile-auto-update")
                        .small()
                        .cursor_pointer()
                        .checked(self.auto_update)
                        .label(SharedString::from(t!("profiles.info.auto_update")))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.auto_update = *checked;
                            cx.notify();
                        })),
                ),
            )
            .child(
                Field::new().col_span(2).description(SharedString::from(t!("profiles.info.insecure_desc"))).child(
                    Switch::new("profile-insecure")
                        .small()
                        .cursor_pointer()
                        .checked(self.insecure)
                        .label(SharedString::from(t!("profiles.info.insecure")))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.insecure = *checked;
                            cx.notify();
                        })),
                ),
            )
    }
}

impl Render for InfoDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.saving.is_some();
        let remote = self.item.kind == ProfileKind::Remote;
        let form = Form::vertical()
            .small()
            .child(
                Field::new()
                    .label(SharedString::from(t!("profiles.info.name")))
                    .required(true)
                    .child(Input::new(&self.name).small()),
            )
            .child(
                Field::new().label(SharedString::from(t!("profiles.info.desc"))).child(Input::new(&self.desc).small()),
            )
            .when(remote, |this| {
                this.child(
                    Field::new()
                        .label(SharedString::from(t!("profiles.info.url")))
                        .required(true)
                        .child(Input::new(&self.url).small()),
                )
            });
        let footer = DialogFooter::new()
            .child(
                Button::new("profile-info-cancel")
                    .cursor_pointer()
                    .label(SharedString::from(t!("common.cancel")))
                    .on_click(cx.listener(|this, _, window, cx| this.radial.close(window, cx))),
            )
            .child(
                Button::new("profile-info-save")
                    .primary()
                    .label(SharedString::from(t!("common.save")))
                    .loading(saving)
                    .disabled(saving)
                    .when(!saving, |this| this.cursor_pointer())
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
        let danger = cx.theme().danger;
        let download = remote.then(|| self.render_download(cx));
        v_flex()
            .gap_4()
            .child(form)
            .children(download)
            .when_some(self.error.clone(), |this, error| this.child(div().text_sm().text_color(danger).child(error)))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> ProfileItem {
        let mut item = ProfileItem::new(ProfileKind::Remote, "Example");
        item.url = Some("https://example.com/sub".into());
        item.option.update_interval = Some(1440);
        item
    }

    #[test]
    fn unchanged_values_make_an_empty_patch() {
        for item in [remote(), ProfileItem::new(ProfileKind::Local, "Local")] {
            let patch = Values::of(&item).patch(&item).unwrap();
            assert!(is_noop(&patch), "{patch:?}");
        }
    }

    #[test]
    fn patches_only_what_changed() {
        let item = remote();
        let mut values = Values::of(&item);
        values.name = "  Renamed ".into();
        values.desc = "  ".into();
        values.url = " https://example.com/new ".into();
        values.user_agent = "clash.meta".into();
        values.interval = "0".into();
        values.timeout = String::new();
        values.strategy = Strategy::CoreProxy;
        values.auto_update = false;
        let patch = values.patch(&item).unwrap();
        assert_eq!(patch.name.as_deref(), Some("Renamed"));
        // 描述本来就没有
        assert_eq!(patch.desc, None);
        assert_eq!(patch.url.as_deref(), Some("https://example.com/new"));
        let option = patch.option.unwrap();
        assert_eq!(option.user_agent.as_deref(), Some("clash.meta"));
        assert_eq!((option.update_interval, option.timeout_seconds), (Some(0), None));
        assert_eq!((option.self_proxy, option.with_proxy), (Some(true), None));
        assert_eq!((option.allow_auto_update, option.danger_accept_invalid_certs), (Some(false), None));

        // 改回默认值时写出来，免得和没写混在一起……只要语义一样就保持原样
        let mut item = remote();
        item.option.self_proxy = Some(true);
        item.option.with_proxy = Some(false);
        let mut values = Values::of(&item);
        assert_eq!(values.strategy, Strategy::CoreProxy);
        values.strategy = Strategy::SystemProxy;
        let option = values.patch(&item).unwrap().option.unwrap();
        assert_eq!((option.self_proxy, option.with_proxy), (Some(false), Some(true)));

        // 本地订阅只改名称和描述
        let local = ProfileItem::new(ProfileKind::Local, "Local");
        let mut values = Values::of(&local);
        values.desc = "notes".into();
        values.url = "not checked".into();
        let patch = values.patch(&local).unwrap();
        assert_eq!(patch.desc, Some(Some("notes".into())));
        assert!(patch.url.is_none() && patch.option.is_none());
    }

    #[test]
    fn rejects_invalid_values() {
        let item = remote();
        let invalid = |f: fn(&mut Values)| {
            let mut values = Values::of(&item);
            f(&mut values);
            values.patch(&item).unwrap_err()
        };
        assert_eq!(invalid(|v| v.name = " ".into()), Invalid::Name);
        assert_eq!(invalid(|v| v.url = "ftp://example.com/".into()), Invalid::Url);
        assert_eq!(invalid(|v| v.url = String::new()), Invalid::Url);
        assert_eq!(invalid(|v| v.interval = "-1".into()), Invalid::Interval);
        assert_eq!(invalid(|v| v.interval = "1.5".into()), Invalid::Interval);
        assert_eq!(invalid(|v| v.timeout = "0".into()), Invalid::Timeout);
    }
}
