//! 订阅和增强项文件的文本编辑（docs/05-profiles.md §7.1），以及增强项的日志。
//! 保存就是 `save_content`：文件属于当前配置时先生成、校验并下发，都通过才写入，否则对话框保持打开。

use std::rc::Rc;

use cg_config::enhance::{ChainLog, ChainLogLevel};
use cg_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT, ProfileItem, ProfileKind};
use cg_config::{Profiles, Uid};
use cg_core::CoreTask;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div, px,
};
use rust_i18n::t;

use super::text_dialog::TextDialog;
use crate::app;
use crate::app::notify::{self, Level};

const LOGS_WIDTH: f32 = 640.;
const LOGS_HEIGHT: f32 = 420.;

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

fn open_editor(item: ProfileItem, owner: Option<String>, text: String, window: &mut Window, cx: &mut App) {
    let title = match (&owner, item.kind.is_profile()) {
        (Some(owner), false) => format!("{} · {owner}", kind_label(&item)).into(),
        _ => kind_label(&item),
    };
    let language = if item.kind == ProfileKind::Script { "javascript" } else { "yaml" };
    let mut dialog = TextDialog::new(title, text).large().language(language);
    if let Some(hint) = hint(&item, owner.as_deref()) {
        dialog = dialog.hint(hint);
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

fn is_problem(log: &ChainLog) -> bool {
    matches!(log.level, ChainLogLevel::Warn | ChainLogLevel::Error)
}

/// 这个增强项在新配置里出错或有警告时一并提示。直接读 watch，界面的模型可能还没收到新配置。
fn report_saved(uid: &Uid, cx: &mut App) {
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
    let theme = cx.theme();
    let sections = sections.iter().map(|(label, logs)| {
        v_flex().gap_1().child(div().text_sm().font_semibold().child(label.clone())).children(logs.iter().map(|log| {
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
                .child(div().flex_1().min_w_0().text_sm().text_color(theme.foreground).child(log.message.clone()))
        }))
    });
    div().id("chain-logs").max_h(px(LOGS_HEIGHT)).overflow_y_scrollbar().child(v_flex().gap_3().children(sections))
}
