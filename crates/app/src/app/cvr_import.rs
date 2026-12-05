//! 从 Clash Verge Rev 导入（docs/04-config.md §8.2）：首次启动时询问，设置页也有入口；导入后显示报告

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cm_config::cvr::{self, FileOutcome, Note, Part, Report};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, InteractiveElement as _, ParentElement as _, PathPromptOptions, SharedString, Styled as _, Window, div, px,
};
use rust_i18n::t;

use super::notify::{self, Level};
use super::{core, hotkeys, models, window};

const DIALOG_WIDTH: f32 = 560.;
/// 报告超出这个高度时滚动
const REPORT_HEIGHT: f32 = 380.;

/// 同一时间只进行一次导入
static IMPORTING: AtomicBool = AtomicBool::new(false);

/// 首次启动时找到 CVR 的数据目录就询问是否导入
pub fn offer(cx: &mut App) {
    let Some(dir) = detected() else { return };
    tracing::info!(dir = %dir.display(), "found Clash Verge Rev data");
    if let Some(handle) = window::handle(cx) {
        let _ = handle.update(cx, |_, window, cx| confirm(dir, true, window, cx));
    }
}

/// 设置页的入口：找到 CVR 的数据目录时直接确认，否则让用户选择目录
pub fn choose(window: &mut Window, cx: &mut App) {
    if let Some(dir) = detected() {
        confirm(dir, false, window, cx);
        return;
    }
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(t!("cvr.choose").into()),
    });
    window
        .spawn(cx, async move |cx| match picked.await {
            Ok(Ok(Some(mut dirs))) if !dirs.is_empty() => {
                let dir = dirs.swap_remove(0);
                let _ = cx.update(|window, cx| {
                    if cvr::looks_like_cvr(&dir) {
                        confirm(dir, false, window, cx);
                    } else {
                        notify::warning(t!("cvr.not_cvr", dir = dir.display()), cx);
                    }
                });
            }
            // Linux 上没有可用的文件选择门户时会失败
            Ok(Err(e)) => {
                tracing::warn!("directory dialog failed: {e:#}");
                let _ = cx.update(|_, cx| notify::warning(t!("profiles.file_dialog_failed"), cx));
            }
            _ => {}
        })
        .detach();
}

fn detected() -> Option<PathBuf> {
    cvr::default_dir().filter(|dir| cvr::looks_like_cvr(dir))
}

fn confirm(dir: PathBuf, first_run: bool, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |dialog, _, cx| {
        let dir = dir.clone();
        let title = if first_run { t!("cvr.found_title") } else { t!("cvr.confirm_title") };
        let description = v_flex()
            .gap_2()
            .child(SharedString::from(t!("cvr.confirm_desc")))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(dir.display().to_string()));
        dialog
            .title(title.into_owned())
            .description(description)
            .width(px(DIALOG_WIDTH))
            .show_cancel(true)
            .ok_text(t!("cvr.import").into_owned())
            .when(first_run, |dialog| dialog.cancel_text(t!("cvr.later").into_owned()))
            .on_ok(move |_, _, cx| {
                start(dir.clone(), cx);
                true
            })
    });
}

fn start(dir: PathBuf, cx: &mut App) {
    if IMPORTING.swap(true, Ordering::AcqRel) {
        notify::warning(t!("cvr.busy"), cx);
        return;
    }
    // 先提交等待去抖的修改，免得之后覆盖导入的设置
    let (settings, base) = (models(cx).settings.clone(), models(cx).base.clone());
    settings.update(cx, |settings, cx| settings.flush(cx));
    base.update(cx, |base, cx| base.flush(cx));
    notify::show(Level::Info, None, t!("cvr.importing"), cx);

    let task = core(cx).import_cvr(dir, Arc::new(hotkeys::normalize));
    cx.spawn(async move |cx| {
        let result = task.await;
        IMPORTING.store(false, Ordering::Release);
        cx.update(|cx| match result {
            Ok(report) => show_report(&report, cx),
            Err(e) => notify::core_error(&e, cx),
        });
    })
    .detach();
}

fn show_report(report: &Report, cx: &mut App) {
    let summary = summary(report);
    let notes: Vec<SharedString> = report.notes.iter().map(|n| note_text(n).into()).collect();
    let failed = report.notes.iter().any(|n| matches!(n, Note::Failed { .. } | Note::ActivateFailed(_)));
    let title: SharedString = if failed { t!("cvr.partly_done") } else { t!("cvr.done") }.into_owned().into();
    let Some(handle) = window::handle(cx) else {
        // 窗口在导入时关掉了：报告写进日志，只发一条通知
        tracing::info!(?report, "import report");
        let level = if failed { Level::Warning } else { Level::Success };
        notify::show(level, Some(title), summary.join("\n"), cx);
        return;
    };
    let _ = handle.update(cx, move |_, window, cx| {
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme();
            let body = v_flex()
                .id("cvr-report")
                .max_h(px(REPORT_HEIGHT))
                .overflow_y_scrollbar()
                .gap_1()
                .pr_3()
                .children(summary.iter().map(|line| div().child(line.clone())))
                .when(!notes.is_empty(), |this| {
                    this.child(
                        div()
                            .mt_2()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(SharedString::from(t!("cvr.notes"))),
                    )
                    .children(notes.iter().map(|note| div().child(SharedString::from(format!("• {note}")))))
                });
            dialog.title(title.clone()).description(body).width(px(DIALOG_WIDTH))
        });
    });
}

/// 导入了什么
fn summary(report: &Report) -> Vec<SharedString> {
    let join = |items: &[String]| items.join(&*t!("cvr.separator"));
    let mut lines = Vec::new();
    let mut push = |line: std::borrow::Cow<str>| lines.push(SharedString::from(line.into_owned()));
    if report.profiles.is_empty() {
        push(t!("cvr.no_profiles"));
    } else {
        push(t!("cvr.profiles", count = report.profiles.len(), names = join(&report.profiles)));
    }
    if report.enhancements > 0 {
        push(t!("cvr.enhancements", count = report.enhancements));
    }
    if !report.replaced.is_empty() {
        push(t!("cvr.replaced", names = join(&report.replaced)));
    }
    if report.settings > 0 {
        push(t!("cvr.settings", count = report.settings));
    }
    if report.base {
        push(t!("cvr.base"));
    }
    if report.dns {
        push(t!("cvr.dns"));
    }
    if !report.ignored.is_empty() {
        push(t!("cvr.ignored", keys = join(&report.ignored)));
    }
    lines
}

fn note_text(note: &Note) -> String {
    match note {
        Note::ProfileFile { name, error, outcome } => {
            let cause = match error {
                Some(error) => t!("cvr.note.file_error", name = name, error = error),
                None => t!("cvr.note.file_missing", name = name),
            };
            t!("cvr.note.file_outcome", cause = cause, outcome = t!(outcome_key(*outcome)))
        }
        Note::UnreadableFile { file, error } => t!("cvr.note.unreadable_file", file = file, error = error),
        Note::Unparsable { file, error } => t!("cvr.note.unparsable", file = file, error = error),
        Note::LegacyKeysConverted { name } => t!("cvr.note.legacy_converted", name = name),
        Note::LegacyKeysInGlobal => t!("cvr.note.legacy_in_global"),
        Note::FileNameConflict { name } => t!("cvr.note.file_name_conflict", name = name),
        Note::PortKept { key, port, kept } => t!("cvr.note.port_kept", key = key, port = port, kept = kept),
        Note::PortBusy { key, port } => t!("cvr.note.port_busy", key = key, port = port),
        Note::ControllerKept { listen } => t!("cvr.note.controller_kept", listen = listen),
        Note::SwitchesSkipped => t!("cvr.note.switches_skipped"),
        Note::BackupSkipped => t!("cvr.note.backup_skipped"),
        Note::UnknownLanguage(language) => t!("cvr.note.unknown_language", language = language),
        Note::UnknownHotkey(entry) => t!("cvr.note.unknown_hotkey", entry = entry),
        Note::HostsInvalid => t!("cvr.note.hosts_invalid"),
        Note::BackedUp(dir) => t!("cvr.note.backed_up", dir = dir.display()),
        Note::ActivateFailed(error) => t!("cvr.note.activate_failed", error = error),
        Note::Failed { part, error } => t!("cvr.note.failed", part = t!(part_key(*part)), error = error),
    }
    .into_owned()
}

fn outcome_key(outcome: FileOutcome) -> &'static str {
    match outcome {
        FileOutcome::Kept => "cvr.note.outcome.kept",
        FileOutcome::Empty => "cvr.note.outcome.empty",
        FileOutcome::NeedsUpdate => "cvr.note.outcome.needs_update",
        FileOutcome::Skipped => "cvr.note.outcome.skipped",
    }
}

fn part_key(part: Part) -> &'static str {
    match part {
        Part::Profiles => "cvr.part.profiles",
        Part::Dns => "cvr.part.dns",
        Part::Base => "cvr.part.base",
        Part::Settings => "cvr.part.settings",
        Part::Core => "cvr.part.core",
        Part::Hotkeys => "cvr.part.hotkeys",
        Part::Icons => "cvr.part.icons",
        Part::Theme => "cvr.part.theme",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        let report = Report {
            profiles: vec!["A".into(), "B".into()],
            enhancements: 2,
            replaced: vec!["A".into()],
            settings: 3,
            base: true,
            dns: true,
            ignored: vec!["x".into()],
            notes: Vec::new(),
        };
        for line in summary(&report) {
            assert!(!line.starts_with("cvr."), "{line}");
        }
        assert_ne!(summary(&Report::default())[0].as_ref(), "cvr.no_profiles");

        let error = || "e".to_owned();
        let outcomes = [FileOutcome::Kept, FileOutcome::Empty, FileOutcome::NeedsUpdate, FileOutcome::Skipped];
        let files = outcomes.into_iter().flat_map(|outcome| {
            [None, Some(error())].map(|error| Note::ProfileFile { name: "n".into(), error, outcome })
        });
        let notes = [
            Note::UnreadableFile { file: "f".into(), error: error() },
            Note::Unparsable { file: "f".into(), error: error() },
            Note::LegacyKeysConverted { name: "n".into() },
            Note::LegacyKeysInGlobal,
            Note::FileNameConflict { name: "n".into() },
            Note::PortKept { key: "mixed-port".into(), port: 7897, kept: 7890 },
            Note::PortBusy { key: "mixed-port".into(), port: 7897 },
            Note::ControllerKept { listen: "127.0.0.1:9097".into() },
            Note::SwitchesSkipped,
            Note::BackupSkipped,
            Note::UnknownLanguage("tt".into()),
            Note::UnknownHotkey("x".into()),
            Note::HostsInvalid,
            Note::BackedUp("/b".into()),
            Note::ActivateFailed(error()),
        ];
        let parts = [
            Part::Profiles,
            Part::Dns,
            Part::Base,
            Part::Settings,
            Part::Core,
            Part::Hotkeys,
            Part::Icons,
            Part::Theme,
        ];
        let failed = parts.map(|part| Note::Failed { part, error: error() });
        for note in notes.into_iter().chain(failed).chain(files) {
            let text = note_text(&note);
            assert!(!text.contains("cvr."), "{note:?}: {text}");
            assert!(!text.contains("%{"), "{note:?}: {text}");
        }
        for key in ["found_title", "confirm_title", "confirm_desc", "import", "later", "busy", "importing", "notes"] {
            let key = format!("cvr.{key}");
            assert_ne!(t!(&key), key);
        }
    }
}
