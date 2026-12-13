//! 日志页：内核的实时日志，按级别显示、搜索、暂停、清空，以只读文本编辑器呈现，支持自由选择复制
//! 与跟随最新一条（docs/06-ui.md §4）。数据在 [`LogsModel`] 里，页面按帧把匹配的日志写入编辑器。

use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use cm_core::streams::LogEntry;
use cm_mihomo::LogLevel;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, FoldRange, HighlightStyleResolver, Input, InputEdit, InputEvent, InputHighlighter, InputState,
    Rope, RopeExt as _,
};
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, HighlightStyle, Hsla, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, px,
};
use rust_i18n::t;

use super::common::{empty, not_running};
use crate::app::logs::LogsModel;
use crate::app::{self};
use crate::fmt;

const LEVELS: [LogLevel; 4] = [LogLevel::Debug, LogLevel::Info, LogLevel::Warning, LogLevel::Error];

/// Editor 会同步测量新增文本的软换行。先显示最新的一屏，再逐帧向前补齐历史。
const ROWS_PER_FRAME: usize = 48;

/// 日志高亮用到的主题色，随主题切换更新
#[derive(Clone, Copy)]
struct LogColors {
    muted: Hsla,
    info: Hsla,
    warning: Hsla,
    danger: Hsla,
}

impl LogColors {
    fn from_app(cx: &App) -> Self {
        let theme = cx.theme();
        Self { muted: theme.muted_foreground, info: theme.info, warning: theme.warning, danger: theme.danger }
    }
}

/// 为只读日志编辑器高亮时间和日志级别（每行格式：`HH:MM:SS  LEVEL  payload`）
struct LogHighlighter {
    text: Rope,
    colors: Rc<Cell<LogColors>>,
}

impl LogHighlighter {
    fn new(colors: Rc<Cell<LogColors>>) -> Self {
        Self { text: Rope::new(), colors }
    }
}

impl InputHighlighter for LogHighlighter {
    fn language(&self) -> SharedString {
        "log".into()
    }

    fn update(
        &mut self,
        _edit: Option<InputEdit>,
        text: &Rope,
        _folding: bool,
        _window: &mut Window,
        _cx: &mut Context<EditorState>,
    ) {
        self.text = text.clone();
    }

    fn styles(
        &self,
        range: &Range<usize>,
        _resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let total = self.text.len();
        let start = range.start.min(total);
        let end = range.end.min(total);
        if start >= end {
            return Vec::new();
        }
        let colors = self.colors.get();
        let start_line = self.text.offset_to_point(start).row;
        let end_line = self.text.offset_to_point(end.saturating_sub(1)).row;
        let mut out = Vec::new();
        let mut cursor = start;
        let push =
            |out: &mut Vec<(Range<usize>, HighlightStyle)>, cursor: &mut usize, to: usize, style: HighlightStyle| {
                let to = to.min(end);
                if to > *cursor {
                    out.push((*cursor..to, style));
                    *cursor = to;
                }
            };
        let colored = |color: Hsla| HighlightStyle { color: Some(color), ..Default::default() };

        for line_ix in start_line..=end_line {
            let line_start = self.text.line_start_offset(line_ix);
            let line = self.text.slice_line(line_ix);
            let line_len = line.len();
            let line_end = self.text.line_end_offset(line_ix);
            if line_len >= 15 {
                let mut prefix = [0u8; 15];
                let mut filled = 0;
                for chunk in line.chunks() {
                    let take = (15 - filled).min(chunk.len());
                    prefix[filled..filled + take].copy_from_slice(&chunk.as_bytes()[..take]);
                    filled += take;
                    if filled == 15 {
                        break;
                    }
                }
                let level_color = match &prefix[10..15] {
                    b"DEBUG" => Some(colors.muted),
                    b"INFO " => Some(colors.info),
                    b"WARN " => Some(colors.warning),
                    b"ERROR" => Some(colors.danger),
                    _ => None,
                };
                if let Some(level_color) = level_color {
                    let time_end = line_start + 8;
                    let level_start = line_start + 10;
                    let level_end = line_start + 15;
                    push(&mut out, &mut cursor, line_start, HighlightStyle::default());
                    push(&mut out, &mut cursor, time_end, colored(colors.muted));
                    push(&mut out, &mut cursor, level_start, HighlightStyle::default());
                    push(&mut out, &mut cursor, level_end, colored(level_color));
                }
            }
            push(&mut out, &mut cursor, line_end, HighlightStyle::default());
        }
        push(&mut out, &mut cursor, end, HighlightStyle::default());
        out
    }

    fn fold_ranges(&self, _text: &Rope) -> Vec<FoldRange> {
        Vec::new()
    }
}

pub struct LogsPage {
    model: Entity<LogsModel>,
    editor: Entity<EditorState>,
    colors: Rc<Cell<LogColors>>,
    search: Entity<InputState>,
    /// 小写的搜索词
    query: String,
    /// 匹配的日志序号，文本只在写入编辑器时格式化
    rows: VecDeque<u64>,
    /// `rows` 中已经写入编辑器的连续区间
    loaded: Range<usize>,
    /// 这个序号之前的日志都检查过了
    seen: u64,
    /// 已应用的级别。搜索词变化时置空，下一帧重新筛选。
    level: Option<LogLevel>,
    _subscriptions: Vec<Subscription>,
}

impl LogsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let models = app::models(cx).clone();
        let model = models.logs.clone();
        let colors = Rc::new(Cell::new(LogColors::from_app(cx)));
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("log")
                .line_number(false)
                .soft_wrap(true)
                .scroll_beyond_last_line(Some(0))
                .folding(false)
                .searchable(true);
            let colors = colors.clone();
            state.set_highlighter_factory(Rc::new(move |_| Some(Box::new(LogHighlighter::new(colors.clone())))), cx);
            state
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("logs.search")));
        let subscriptions = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&editor, |_, _, cx| cx.notify()),
            cx.subscribe(&search, |this, search, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.query = search.read(cx).value().to_lowercase();
                    this.level = None;
                    cx.notify();
                }
            }),
        ];
        Self {
            model,
            editor,
            colors,
            search,
            query: String::new(),
            rows: VecDeque::new(),
            loaded: 0..0,
            seen: 0,
            level: None,
            _subscriptions: subscriptions,
        }
    }

    fn jump_to_bottom(state: &mut EditorState, cx: &mut Context<EditorState>) {
        let end = state.text().len();
        state.set_selected_range(end..end, cx);
        // 下一次布局才知道实际高度，Editor 会将偏移限制在滚动范围内。
        state.set_scroll_y_f64(f64::MIN, cx);
    }

    /// 更新匹配的序号，返回编辑器里仍能复用的行在新列表中的位置。
    fn sync_rows(&mut self, cx: &App) -> Range<usize> {
        let model = self.model.read(cx);
        let level = model.level();
        let gone = if self.level == Some(level) {
            self.rows.partition_point(|&seq| seq < model.first())
        } else {
            self.level = Some(level);
            self.seen = model.first();
            self.rows.len()
        };
        self.rows.drain(..gone);
        self.rows.extend(
            (self.seen.max(model.first())..model.end())
                .filter(|&seq| model.get(seq).is_some_and(|entry| matches(entry, level, &self.query))),
        );
        self.seen = model.end();
        self.loaded.start.saturating_sub(gone)..self.loaded.end.saturating_sub(gone)
    }

    fn format_rows(&self, range: Range<usize>, cx: &App) -> String {
        let model = self.model.read(cx);
        let mut text = String::new();
        for entry in self.rows.range(range).filter_map(|&seq| model.get(seq)) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format_entry(entry));
        }
        text
    }

    /// 同一帧内合并多批通知。跟随状态按上次布局判断，避免把刚补入的历史误判为用户上翻。
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let kept = self.sync_rows(cx);
        let state = self.editor.read(cx);
        let follow = state.selected_range().is_empty()
            && state.visible_row_range().is_none_or(|visible| visible.end + 2 >= self.loaded.len());
        let removed = self.loaded.len() - kept.len();
        self.loaded = next_batch(&kept, self.rows.len());
        if self.loaded.len() < self.rows.len() {
            window.request_animation_frame();
        }
        if removed == 0 && self.loaded == kept {
            return follow;
        }
        if kept.is_empty() {
            let initial = self.format_rows(self.loaded.clone(), cx);
            self.editor.update(cx, |state, cx| {
                state.set_value(initial, window, cx);
                Self::jump_to_bottom(state, cx);
            });
            return true;
        }
        let mut prefix = self.format_rows(self.loaded.start..kept.start, cx);
        if !prefix.is_empty() {
            prefix.push('\n');
        }
        let suffix = self.format_rows(kept.end..self.loaded.end, cx);
        self.editor.update(cx, |state, cx| {
            let selection = state.selected_range();
            let reversed = state.is_selection_reversed();
            let mut scroll = state.scroll_offset();
            let removed_bytes = state.text().line_start_offset(removed);
            let added_bytes = prefix.len();
            if removed > 0 || added_bytes > 0 {
                // 补历史或挤掉旧日志时，按软换行前后的实际行数差保持视口位置。
                let before = state.display_map().wrap_row_count();
                state.set_selected_range(0..removed_bytes, cx);
                state.replace(prefix, window, cx);
                let after = state.display_map().wrap_row_count();
                scroll.y += state.line_height().unwrap_or_default() * (before as f32 - after as f32);
            }
            if !suffix.is_empty() {
                let end = state.text().len();
                state.set_selected_range(end..end, cx);
                state.insert(format!("\n{suffix}"), window, cx);
            }
            if follow {
                Self::jump_to_bottom(state, cx);
            } else {
                let shift = |pos: usize| pos.saturating_sub(removed_bytes) + added_bytes;
                state.set_selected_range_with_direction(shift(selection.start)..shift(selection.end), reversed, cx);
                state.set_scroll_offset(scroll, cx);
            }
        });
        follow
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let (level, paused) = (model.level(), model.paused());
        let status = if paused && model.held() > 0 {
            Some(t!("logs.held", n = model.held()))
        } else if model.dropped() > 0 {
            Some(t!("logs.dropped", n = model.dropped()))
        } else {
            None
        };
        let buttons = LEVELS.iter().map(|l| {
            Button::new(l.as_str())
                .cursor_pointer()
                .label(SharedString::from(t!(format!("logs.{}", l.as_str()))))
                .selected(level == *l)
        });
        let model = self.model.clone();
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(ButtonGroup::new("level").outline().compact().small().children(buttons).on_click({
                let model = model.clone();
                move |selected: &Vec<usize>, _, cx| {
                    if let Some(&ix) = selected.first() {
                        model.update(cx, |model, cx| model.set_level(LEVELS[ix], cx));
                    }
                }
            }))
            .child(
                div()
                    .w(px(240.))
                    .child(Input::new(&self.search).small().prefix(Icon::from(Lucide::Search).small()).cleanable(true)),
            )
            .child(div().flex_1())
            .when_some(status, |this, status| {
                this.child(div().text_xs().text_color(cx.theme().muted_foreground).child(SharedString::from(status)))
            })
            .child(
                Button::new("pause")
                    .small()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(if paused { Lucide::Play } else { Lucide::Pause }))
                    .label(SharedString::from(if paused { t!("logs.resume") } else { t!("logs.pause") }))
                    .on_click({
                        let model = model.clone();
                        move |_, _, cx| model.update(cx, |model, cx| model.set_paused(!paused, cx))
                    }),
            )
            .child(
                Button::new("clear")
                    .small()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::from(Lucide::Trash))
                    .label(SharedString::from(t!("logs.clear")))
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.clear(cx))),
            )
    }

    fn render_editor(&self, show_jump: bool, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                Editor::new(&self.editor).readonly(true).bordered(false).appearance(false).text_xs().h_full().w_full(),
            )
            .when(show_jump, |this| {
                this.child(
                    div().absolute().bottom_4().right_4().child(
                        Button::new("jump-latest")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .icon(Icon::from(Lucide::ChevronDown))
                            .label(SharedString::from(t!("logs.jump_latest")))
                            .on_click(cx.listener(|this, _, _, cx| this.editor.update(cx, Self::jump_to_bottom))),
                    ),
                )
            })
    }
}

impl Render for LogsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.colors.set(LogColors::from_app(cx));
        let follow = self.sync(window, cx);
        let run = app::models(cx).run.read(cx).get().clone();
        let body = if !self.rows.is_empty() {
            self.render_editor(!follow, cx).into_any_element()
        } else if !run.core.is_running() {
            not_running(&run.core).into_any_element()
        } else if self.query.is_empty() {
            empty(Lucide::ScrollText, t!("logs.empty"), None).into_any_element()
        } else {
            empty(Lucide::Search, t!("logs.no_match"), None).into_any_element()
        };
        v_flex().size_full().child(self.render_header(cx)).child(div().flex_1().min_h_0().child(body))
    }
}

/// 先追上实时日志，剩余的帧预算用来向前补历史。
fn next_batch(kept: &Range<usize>, total: usize) -> Range<usize> {
    if kept.is_empty() {
        return total.saturating_sub(ROWS_PER_FRAME)..total;
    }
    let append = (total - kept.end).min(ROWS_PER_FRAME);
    kept.start.saturating_sub(ROWS_PER_FRAME - append)..kept.end + append
}

/// 不低于所选级别，并且包含搜索词（不区分大小写）
fn matches(entry: &LogEntry, level: LogLevel, query: &str) -> bool {
    entry.level >= level && (query.is_empty() || entry.payload.to_lowercase().contains(query))
}

fn format_entry(entry: &LogEntry) -> String {
    let label = match entry.level {
        LogLevel::Debug => "DEBUG",
        LogLevel::Info => "INFO ",
        LogLevel::Warning => "WARN ",
        LogLevel::Error | LogLevel::Silent => "ERROR",
    };
    let time = fmt::local_time(entry.time, "%H:%M:%S");
    let payload = entry.payload.replace(['\r', '\n'], " ");
    format!("{time}  {label}  {payload}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::logs::CAPACITY;

    #[test]
    fn full_buffer_starts_at_tail_and_loads_history_in_bounded_steps() {
        let mut loaded = next_batch(&(0..0), CAPACITY);
        assert_eq!(loaded, CAPACITY - ROWS_PER_FRAME..CAPACITY);
        while loaded.start > 0 {
            let next = next_batch(&loaded, CAPACITY);
            assert_eq!(next.end, CAPACITY);
            assert!((1..=ROWS_PER_FRAME).contains(&(loaded.start - next.start)));
            loaded = next;
        }
        assert_eq!(next_batch(&loaded, CAPACITY), loaded);
    }

    #[test]
    fn live_entries_take_priority_during_backfill() {
        let kept = 100..150;
        assert_eq!(next_batch(&kept, 155), 100 - (ROWS_PER_FRAME - 5)..155);
        assert_eq!(next_batch(&kept, 350), 100..150 + ROWS_PER_FRAME);
        assert_eq!(next_batch(&(0..0), 0), 0..0);
    }
}
