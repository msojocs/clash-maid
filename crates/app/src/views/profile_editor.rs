//! 订阅和增强项文件的文本编辑（docs/05-profiles.md §7.1），以及增强项的日志。
//! 保存就是 `save_content`：文件属于当前配置时先生成、校验并下发，都通过才写入，否则对话框保持打开。
//! 脚本可以试运行：不保存，结果在另一个对话框里。

use std::rc::Rc;

use cm_config::enhance::{ChainLog, ChainLogLevel, Delta, KeyChange, ScriptTrial, Shape};
use cm_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT, ProfileItem, ProfileKind};
use cm_config::{Profiles, Uid};
use cm_core::CoreTask;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Task, Window, div,
    px,
};
use rust_i18n::t;

use super::text_dialog::TextDialog;
use crate::app;
use crate::app::notify::{self, Level};

const LOGS_WIDTH: f32 = 640.;
const LOGS_HEIGHT: f32 = 420.;
const TRIAL_WIDTH: f32 = 720.;
const TRIAL_HEIGHT: f32 = 480.;
/// 变化列表里标量值最多显示的字符数
const SCALAR_CHARS: usize = 40;

/// 绑定了这个增强项的订阅
pub fn owner<'a>(profiles: &'a Profiles, uid: &str) -> Option<&'a ProfileItem> {
    profiles.items.iter().find(|p| p.kind.is_profile() && p.option.chain().any(|(_, u)| u == uid))
}

/// 增强项的类型名
pub fn enhancement_label(kind: &ProfileKind, uid: &str) -> Option<SharedString> {
    let key = match (kind, uid) {
        (_, GLOBAL_MERGE) => "editor.global_merge",
        (_, GLOBAL_SCRIPT) => "editor.global_script",
        (ProfileKind::Merge, _) => "editor.merge",
        (ProfileKind::Script, _) => "editor.script",
        (ProfileKind::Rules, _) => "editor.rules",
        (ProfileKind::Proxies, _) => "editor.proxies",
        (ProfileKind::Groups, _) => "editor.groups",
        _ => return None,
    };
    Some(t!(key).into())
}

pub fn enhancement_icon(kind: &ProfileKind) -> Lucide {
    match kind {
        ProfileKind::Script => Lucide::FileCode,
        ProfileKind::Rules => Lucide::ListOrdered,
        ProfileKind::Proxies => Lucide::Server,
        ProfileKind::Groups => Lucide::Boxes,
        _ => Lucide::Layers,
    }
}

/// 增强项的类型名；订阅返回自己的名字
fn kind_label(item: &ProfileItem) -> SharedString {
    enhancement_label(&item.kind, &item.uid).unwrap_or_else(|| item.name.clone().into())
}

fn hint(item: &ProfileItem, owner: Option<&str>) -> Option<SharedString> {
    let name = owner.unwrap_or_default();
    let hint = match (&item.kind, item.uid.as_str()) {
        (ProfileKind::Remote, _) => t!("editor.hint_remote"),
        (_, GLOBAL_MERGE) => t!("editor.hint_global_merge"),
        (_, GLOBAL_SCRIPT) => t!("editor.hint_global_script"),
        (ProfileKind::Merge, _) => t!("editor.hint_merge", name = name),
        (ProfileKind::Script, _) => t!("editor.hint_script", name = name),
        (ProfileKind::Rules, _) => t!("editor.hint_rules", name = name),
        (ProfileKind::Proxies | ProfileKind::Groups, _) => t!("editor.hint_named", name = name),
        _ => return None,
    };
    Some(hint.into())
}

/// 读出文件内容后打开编辑器
pub fn edit_file(uid: Uid, window: &mut Window, cx: &mut App) {
    let profiles = app::models(cx).profiles.read(cx).get().clone();
    let Some(item) = profiles.find(&uid).cloned() else { return };
    let owner = owner(&profiles, &uid).map(|p| p.name.clone());
    let read = app::core(cx).profiles().read_content(uid);
    window
        .spawn(cx, async move |cx| {
            let text = read.await;
            let _ = cx.update(|window, cx| match text {
                Ok(text) => open_editor(item, owner, text, window, cx),
                Err(e) => notify::core_error(&e, cx),
            });
        })
        .detach();
}

/// 用给定的内容打开文本编辑，例如可视化编辑中尚未保存的修改
pub fn edit_text(uid: &Uid, text: String, window: &mut Window, cx: &mut App) {
    let profiles = app::models(cx).profiles.read(cx).get().clone();
    let Some(item) = profiles.find(uid).cloned() else { return };
    let owner = owner(&profiles, uid).map(|p| p.name.clone());
    open_editor(item, owner, text, window, cx);
}

fn open_editor(item: ProfileItem, owner: Option<String>, text: String, window: &mut Window, cx: &mut App) {
    let title: SharedString = match (&owner, item.kind.is_profile()) {
        (Some(owner), false) => format!("{} · {owner}", kind_label(&item)).into(),
        _ => kind_label(&item),
    };
    let language = if item.kind == ProfileKind::Script { "javascript" } else { "yaml" };
    let mut dialog = TextDialog::new(title.clone(), text).large().language(language);
    if let Some(hint) = hint(&item, owner.as_deref()) {
        dialog = dialog.hint(hint);
    }
    if item.kind == ProfileKind::Script {
        let uid = item.uid.clone();
        dialog = dialog.action(t!("editor.try_run"), Lucide::Play, move |code, window, cx| {
            try_script(uid.clone(), title.clone(), code, window, cx)
        });
    }
    let uid = item.uid.clone();
    dialog
        // 保存本身包含校验
        .validate(move |text, cx| {
            let core = app::core(cx);
            let task = core.profiles().save_content(item.uid.clone(), text);
            CoreTask::spawn(core.rt(), async move { task.await.map(drop) })
        })
        .on_save(move |_, cx| report_saved(&uid, cx))
        .open(window, cx);
}

/// 试运行编辑框里的代码，完成后打开结果对话框
fn try_script(uid: Uid, title: SharedString, code: String, window: &mut Window, cx: &mut App) -> Task<()> {
    let task = app::core(cx).profiles().try_script(uid, code);
    window.spawn(cx, async move |cx| {
        let trial = task.await;
        let _ = cx.update(|window, cx| match trial {
            Ok(trial) => show_trial(title, trial, window, cx),
            Err(e) => notify::core_error(&e, cx),
        });
    })
}

struct Trial {
    logs: Vec<ChainLog>,
    error: Option<SharedString>,
    changes: Vec<KeyChange>,
    /// 脚本返回的配置
    result: Option<SharedString>,
}

fn show_trial(title: SharedString, trial: ScriptTrial, window: &mut Window, cx: &mut App) {
    let (error, result) = match trial.result {
        Ok(yaml) => (None, Some(SharedString::from(yaml))),
        Err(e) => (Some(e.to_string().into()), None),
    };
    let trial = Rc::new(Trial { logs: trial.logs, error, changes: trial.changes, result });
    let title: SharedString = t!("editor.trial_title", name = title).into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let result = trial.result.clone();
        let result_title = title.clone();
        let footer = DialogFooter::new()
            .when_some(result, |this, result| {
                this.child(
                    Button::new("view-result")
                        .ghost()
                        .cursor_pointer()
                        .icon(Icon::from(Lucide::Eye))
                        .label(SharedString::from(t!("editor.trial_view_result")))
                        .on_click(move |_, window, cx| {
                            TextDialog::new(result_title.clone(), result.to_string())
                                .large()
                                .language("yaml")
                                .readonly()
                                .open(window, cx)
                        }),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("close")
                    .primary()
                    .cursor_pointer()
                    .label(SharedString::from(t!("common.close")))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );
        dialog.title(title.clone()).w(px(TRIAL_WIDTH)).child(render_trial(&trial, cx)).footer(footer)
    });
}

fn render_trial(trial: &Trial, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let heading = |text: SharedString| div().text_sm().font_semibold().child(text);
    let muted = |text: SharedString| div().text_sm().text_color(theme.muted_foreground).child(text);
    let console = if trial.logs.is_empty() {
        vec![muted(t!("editor.trial_no_output").into()).into_any_element()]
    } else {
        trial.logs.iter().map(|log| log_row(log, cx).into_any_element()).collect()
    };
    let changes = if trial.changes.is_empty() {
        vec![muted(t!("editor.trial_no_changes").into()).into_any_element()]
    } else {
        trial.changes.iter().map(|change| change_row(change, cx).into_any_element()).collect()
    };
    let body = v_flex()
        .gap_3()
        .child(muted(t!("editor.trial_hint").into()))
        .when_some(trial.error.clone(), |this, error| {
            this.child(v_flex().gap_1().child(heading(t!("editor.trial_error").into())).child(
                div().text_sm().font_family(theme.mono_font_family.clone()).text_color(theme.danger).child(error),
            ))
        })
        .child(v_flex().gap_1().child(heading(t!("editor.trial_console").into())).children(console))
        .when(trial.error.is_none(), |this| {
            let title = t!("editor.trial_changes", n = trial.changes.len());
            this.child(v_flex().gap_1().child(heading(title.into())).children(changes))
        });
    div().id("script-trial").max_h(px(TRIAL_HEIGHT)).overflow_y_scrollbar().child(body)
}

/// `+` 新增、`−` 删除、`~` 修改，后面是值的概况
fn change_row(change: &KeyChange, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (mark, color, text) = match (&change.before, &change.after) {
        (Some(before), Some(after)) => ("~", theme.warning, changed_text(before, after, change.delta)),
        (Some(before), None) => ("−", theme.danger, shape_text(before)),
        (None, after) => ("+", theme.success, after.as_ref().map(shape_text).unwrap_or_default()),
    };
    h_flex()
        .gap_2()
        .text_sm()
        .child(div().w(px(12.)).text_color(color).font_semibold().child(mark))
        .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.foreground).child(change.key.clone()))
        .child(div().flex_1().min_w_0().truncate().text_color(theme.muted_foreground).child(text))
}

fn changed_text(before: &Shape, after: &Shape, delta: Option<Delta>) -> String {
    let text = format!("{} → {}", shape_text(before), shape_text(after));
    let Some(delta) = delta else { return text };
    let parts: Vec<String> = [("+", delta.added), ("−", delta.removed), ("~", delta.changed)]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(mark, n)| format!("{mark}{n}"))
        .collect();
    let detail = if parts.is_empty() { t!("editor.trial_reordered").into() } else { parts.join(" ") };
    format!("{text} ({detail})")
}

fn shape_text(shape: &Shape) -> String {
    match shape {
        Shape::Scalar(value) if value.chars().count() > SCALAR_CHARS => {
            format!("{}…", value.chars().take(SCALAR_CHARS).collect::<String>())
        }
        Shape::Scalar(value) => value.clone(),
        Shape::List(n) => t!("editor.trial_items", n = n).into(),
        Shape::Map(n) => t!("editor.trial_keys", n = n).into(),
    }
}

fn is_problem(log: &ChainLog) -> bool {
    matches!(log.level, ChainLogLevel::Warn | ChainLogLevel::Error)
}

/// 这个增强项在新配置里出错或有警告时一并提示。直接读 watch，界面的模型可能还没收到新配置。
pub(super) fn report_saved(uid: &Uid, cx: &mut App) {
    let runtime = app::core(cx).runtime_config().borrow().clone();
    let logs = runtime.as_ref().and_then(|r| r.chain_logs.get(uid));
    let problems: Vec<&str> =
        logs.into_iter().flatten().filter(|l| is_problem(l)).map(|l| l.message.as_str()).collect();
    if problems.is_empty() {
        notify::success(t!("editor.saved"), cx);
    } else {
        notify::show(Level::Warning, Some(t!("editor.saved_with_problems").into()), problems.join("\n"), cx);
    }
}

/// 当前配置里这些增强项的日志
pub fn chain_logs(uids: &[Uid], cx: &App) -> Vec<(Uid, Vec<ChainLog>)> {
    let runtime = app::models(cx).runtime.read(cx).get().clone();
    let Some(runtime) = runtime else { return Vec::new() };
    uids.iter()
        .filter_map(|uid| runtime.chain_logs.get(uid).filter(|l| !l.is_empty()).map(|l| (uid.clone(), l.clone())))
        .collect()
}

/// 日志里最严重的级别对应的颜色
pub fn logs_color(logs: &[(Uid, Vec<ChainLog>)], cx: &App) -> Hsla {
    let theme = cx.theme();
    let levels = || logs.iter().flat_map(|(_, l)| l).map(|l| l.level);
    if levels().any(|l| l == ChainLogLevel::Error) {
        theme.danger
    } else if levels().any(|l| l == ChainLogLevel::Warn) {
        theme.warning
    } else {
        theme.muted_foreground
    }
}

/// 打开时的快照，每个增强项一段
pub fn show_logs(title: SharedString, logs: Vec<(Uid, Vec<ChainLog>)>, window: &mut Window, cx: &mut App) {
    let profiles = app::models(cx).profiles.read(cx).get().clone();
    let sections: Rc<Vec<(SharedString, Vec<ChainLog>)>> = Rc::new(
        logs.into_iter()
            .map(|(uid, logs)| {
                let label = profiles.find(&uid).map_or_else(|| uid.to_string().into(), kind_label);
                (label, logs)
            })
            .collect(),
    );
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog.title(title.clone()).w(px(LOGS_WIDTH)).child(render_logs(&sections, cx))
    });
}

fn render_logs(sections: &[(SharedString, Vec<ChainLog>)], cx: &App) -> impl IntoElement {
    let sections = sections.iter().map(|(label, logs)| {
        v_flex()
            .gap_1()
            .child(div().text_sm().font_semibold().child(label.clone()))
            .children(logs.iter().map(|log| log_row(log, cx)))
    });
    div().id("chain-logs").max_h(px(LOGS_HEIGHT)).overflow_y_scrollbar().child(v_flex().gap_3().children(sections))
}

fn log_row(log: &ChainLog, cx: &App) -> impl IntoElement {
    // 与 console 的方法名一致
    let (tag, name) = match log.level {
        ChainLogLevel::Error => (Tag::danger(), "error"),
        ChainLogLevel::Warn => (Tag::warning(), "warn"),
        ChainLogLevel::Info => (Tag::info(), "info"),
        ChainLogLevel::Log => (Tag::secondary(), "log"),
    };
    h_flex()
        .gap_2()
        .items_start()
        .child(tag.xsmall().child(name))
        .child(div().flex_1().min_w_0().text_sm().text_color(cx.theme().foreground).child(log.message.clone()))
}
