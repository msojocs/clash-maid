//! 日志页：内核的实时日志，按级别显示、搜索、暂停、清空，以只读文本编辑器呈现，支持自由选择复制
//! 与跟随最新一条（docs/06-ui.md §4）。数据在 [`LogsModel`] 里，页面只维护匹配日志的文本缓冲。

use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use cg_core::streams::LogEntry;
use cg_mihomo::LogLevel;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, FoldRange, HighlightStyleResolver, Input, InputEdit, InputEvent, InputHighlighter, InputState,
    Position, Rope, RopeExt as _,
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
    /// 当前显示在编辑器里的日志：`(序号, 格式化后的单行文本)`
    rows: VecDeque<(u64, String)>,
    /// 这个序号之前的日志都检查过了
    seen: u64,
    /// 上次同步时的级别
    level: LogLevel,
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
                .folding(false)
                .searchable(true);
            let colors = colors.clone();
            state.set_highlighter_factory(Rc::new(move |_| Some(Box::new(LogHighlighter::new(colors.clone())))), cx);
            state
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("logs.search")));
        let subscriptions = vec![
            cx.observe_in(&model, window, |this, _, window, cx| this.sync(window, cx)),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.observe(&editor, |_, _, cx| cx.notify()),
            cx.subscribe_in(&search, window, |this, search, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    this.query = search.read(cx).value().to_lowercase();
                    this.rebuild(window, cx);
                }
            }),
        ];
        let level = model.read(cx).level();
        let mut page = Self {
            model,
            editor,
            colors,
            search,
            query: String::new(),
            rows: VecDeque::new(),
            seen: 0,
            level,
            _subscriptions: subscriptions,
        };
        page.rebuild(window, cx);
        page
    }

    fn is_at_bottom(&self, cx: &App) -> bool {
        let state = self.editor.read(cx);
        if !state.selected_range().is_empty() {
            return false;
        }
        match state.visible_row_range() {
            None => true,
            Some(visible) => visible.end + 2 >= self.rows.len(),
        }
    }

    fn jump_to_bottom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let last_line = self.rows.len().saturating_sub(1) as u32;
        self.editor.update(cx, |state, cx| {
            state.set_cursor_position(Position::new(last_line, 0), window, cx);
        });
        cx.notify();
    }

    fn joined_text(&self) -> String {
        let capacity: usize = self.rows.iter().map(|(_, line)| line.len() + 1).sum();
        let mut text = String::with_capacity(capacity);
        for (ix, (_, line)) in self.rows.iter().enumerate() {
            if ix > 0 {
                text.push('\n');
            }
            text.push_str(line);
        }
        text
    }

    /// 重新筛选全部日志
    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        self.level = model.level();
        self.rows = (model.first()..model.end())
            .filter_map(|seq| {
                let entry = model.get(seq)?;
                matches(entry, self.level, &self.query).then(|| (seq, format_entry(entry)))
            })
            .collect();
        self.seen = model.end();
        let text = self.joined_text();
        let last_line = self.rows.len().saturating_sub(1) as u32;
        self.editor.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            if !self.rows.is_empty() {
                state.set_cursor_position(Position::new(last_line, 0), window, cx);
            }
        });
        cx.notify();
    }

    /// 去掉挤出缓冲的，接上新来的；若用户正在选区或向上翻看则保留选区与滚动位置
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        if model.level() != self.level {
            return self.rebuild(window, cx);
        }
        let first = model.first();
        let gone = self.rows.iter().take_while(|(seq, _)| *seq < first).count();
        let mut added = Vec::new();
        for seq in self.seen.max(first)..model.end() {
            if let Some(entry) = model.get(seq)
                && matches(entry, self.level, &self.query)
            {
                added.push((seq, format_entry(entry)));
            }
        }
        self.seen = model.end();
        if gone == 0 && added.is_empty() {
            cx.notify();
            return;
        }

        let (follow, selection, reversed, scroll_offset) = {
            let state = self.editor.read(cx);
            let selection = state.selected_range();
            let reversed = state.is_selection_reversed();
            let scroll_offset = state.scroll_offset();
            let follow = selection.is_empty()
                && match state.visible_row_range() {
                    None => true,
                    Some(visible) => visible.end + 2 >= self.rows.len(),
                };
            (follow, selection, reversed, scroll_offset)
        };

        let removed_bytes: usize = self.rows.drain(..gone).map(|(_, line)| line.len() + 1).sum();
        self.rows.extend(added);

        let text = self.joined_text();
        let last_line = self.rows.len().saturating_sub(1) as u32;
        self.editor.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            if follow && !self.rows.is_empty() {
                state.set_cursor_position(Position::new(last_line, 0), window, cx);
            } else {
                let new_len = state.text().len();
                if !selection.is_empty() || selection.start > 0 {
                    let start = selection.start.saturating_sub(removed_bytes).min(new_len);
                    let end = selection.end.saturating_sub(removed_bytes).min(new_len);
                    state.set_selected_range_with_direction(start..end, reversed, cx);
                }
                state.set_scroll_offset(scroll_offset, cx);
            }
        });
        cx.notify();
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

    fn render_editor(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let show_jump = !self.is_at_bottom(cx);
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
                            .on_click(cx.listener(|this, _, window, cx| this.jump_to_bottom(window, cx))),
                    ),
                )
            })
    }
}

impl Render for LogsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.colors.set(LogColors::from_app(cx));
        let run = app::models(cx).run.read(cx).get().clone();
        let body = if !self.rows.is_empty() {
            self.render_editor(cx).into_any_element()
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
