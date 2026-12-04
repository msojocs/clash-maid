//! 日志页：内核的实时日志，按级别显示、搜索、暂停、清空，跟随最新一条（docs/06-ui.md §4）。
//! 数据在 [`LogsModel`] 里；页面只记下匹配的日志的序号，随数据增量更新。

use std::collections::VecDeque;

use cg_core::streams::LogEntry;
use cg_mihomo::LogLevel;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Hsla, IntoElement, ParentElement as _, Render, SharedString,
    StyleRefinement, Styled as _, Subscription, Window, div, px,
};
use rust_i18n::t;

use super::common::{empty, not_running};
use crate::app::logs::LogsModel;
use crate::app::{self};
use crate::fmt;

const LEVELS: [LogLevel; 4] = [LogLevel::Debug, LogLevel::Info, LogLevel::Warning, LogLevel::Error];
/// 单行日志的高度，用来在渲染之前估算滚动范围
const ROW_H: f32 = 20.0;

pub struct LogsPage {
    model: Entity<LogsModel>,
    scroller: Entity<MessageScrollerState>,
    search: Entity<InputState>,
    /// 小写的搜索词
    query: String,
    /// 显示的日志的序号
    rows: VecDeque<u64>,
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
        model.update(cx, |model, cx| model.acquire(cx));
        cx.on_release(|this, cx| this.model.update(cx, |model, _| model.release())).detach();

        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx).with_uniform_item_height(px(ROW_H)));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("logs.search")));
        let subscriptions = vec![
            cx.observe(&model, |this, _, cx| this.sync(cx)),
            cx.observe(&models.run, |_, _, cx| cx.notify()),
            cx.subscribe(&search, |this, search, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.query = search.read(cx).value().to_lowercase();
                    this.rebuild(cx);
                }
            }),
        ];
        let level = model.read(cx).level();
        let mut page = Self {
            model,
            scroller,
            search,
            query: String::new(),
            rows: VecDeque::new(),
            seen: 0,
            level,
            _subscriptions: subscriptions,
        };
        page.rebuild(cx);
        page
    }

    /// 重新筛选全部日志
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        self.level = model.level();
        self.rows = (model.first()..model.end())
            .filter(|&seq| model.get(seq).is_some_and(|e| matches(e, self.level, &self.query)))
            .collect();
        self.seen = model.end();
        let count = self.rows.len();
        self.scroller.update(cx, |scroller, cx| scroller.reset(count, cx));
        cx.notify();
    }

    /// 去掉挤出缓冲的，接上新来的
    fn sync(&mut self, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        if model.level() != self.level {
            return self.rebuild(cx);
        }
        let first = model.first();
        let gone = self.rows.iter().take_while(|&&seq| seq < first).count();
        self.rows.drain(..gone);
        let before = self.rows.len();
        for seq in self.seen.max(first)..model.end() {
            if model.get(seq).is_some_and(|e| matches(e, self.level, &self.query)) {
                self.rows.push_back(seq);
            }
        }
        self.seen = model.end();
        let added = self.rows.len() - before;
        self.scroller.update(cx, |scroller, cx| {
            if gone > 0 {
                scroller.splice(0..gone, 0, cx);
            }
            if added > 0 {
                scroller.append(added, cx);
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

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = cx.entity();
        MessageScroller::new("logs", self.scroller.clone(), move |ix, _, cx| {
            let page = page.read(cx);
            let entry = page.rows.get(ix).and_then(|&seq| page.model.read(cx).get(seq));
            match entry {
                Some(entry) => render_entry(entry, cx).into_any_element(),
                None => div().into_any_element(),
            }
        })
        .with_row_style(StyleRefinement::default().pb(px(2.)))
        .with_jump_button_label(SharedString::from(t!("logs.jump_latest")))
    }
}

impl Render for LogsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let run = app::models(cx).run.read(cx).get().clone();
        let body = if !self.rows.is_empty() {
            self.render_list(cx).into_any_element()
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

fn render_entry(entry: &LogEntry, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (label, color): (&str, Hsla) = match entry.level {
        LogLevel::Debug => ("DEBUG", theme.muted_foreground),
        LogLevel::Info => ("INFO", theme.info),
        LogLevel::Warning => ("WARN", theme.warning),
        LogLevel::Error | LogLevel::Silent => ("ERROR", theme.danger),
    };
    let time = fmt::local_time(entry.time, "%H:%M:%S");
    h_flex()
        .items_start()
        .gap_3()
        .text_xs()
        .font_family(theme.mono_font_family.clone())
        .child(div().flex_none().text_color(theme.muted_foreground).child(time))
        .child(div().flex_none().w(px(40.)).text_color(color).child(label))
        .child(div().flex_1().min_w_0().child(entry.payload.clone()))
}
