//! 在对话框里编辑较长的文本（PAC 脚本、绕过列表、订阅和增强项文件等，docs/06-ui.md §5）。可以在保存前异步校验，
//! 校验失败时对话框保持打开，错误显示在编辑框下面。超过 1 MiB 的文本先只读打开（docs/05-profiles.md §7.1）。
//! 也可以只用来查看。

use std::cell::Cell;
use std::rc::Rc;

use cg_core::CoreTask;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window, div, px,
};
use rust_i18n::t;

use super::common::RadialDialog;

const DIALOG_WIDTH: f32 = 720.;
const EDITOR_HEIGHT: f32 = 360.;
/// `large` 对话框的宽度；编辑框的高度随窗口变化，标题、说明和按钮大约占这么高
const LARGE_WIDTH: f32 = 960.;
const LARGE_CHROME: f32 = 300.;
const LARGE_EDITOR_HEIGHT: (f32, f32) = (200., 640.);
/// 超过这个大小先只读打开，编辑器处理很大的文件可能卡顿
const READONLY_BYTES: usize = 1024 * 1024;

type Validate = Box<dyn Fn(String, &App) -> CoreTask<()>>;
type Apply = Box<dyn Fn(String, &mut App)>;
type Action = Rc<dyn Fn(String, &mut Window, &mut App) -> Task<()>>;

pub struct TextDialog {
    title: SharedString,
    /// 编辑框上方的说明
    hint: Option<SharedString>,
    /// 代码高亮的语言，None 为纯文本
    language: Option<&'static str>,
    text: String,
    /// “恢复默认”填入的内容，None 时不显示这个按钮
    default: Option<String>,
    validate: Option<Validate>,
    apply: Option<Apply>,
    action: Option<(SharedString, Lucide, Action)>,
    presets: Vec<Preset>,
    large: bool,
    readonly: bool,
}

/// 编辑框上方的按钮：把这几行加到列表里，已有的不重复
#[derive(Clone)]
pub struct Preset {
    pub label: SharedString,
    pub lines: Vec<String>,
}

impl TextDialog {
    pub fn new(title: impl Into<SharedString>, text: String) -> Self {
        Self {
            title: title.into(),
            hint: None,
            language: None,
            text,
            default: None,
            validate: None,
            apply: None,
            action: None,
            presets: Vec::new(),
            large: false,
            readonly: false,
        }
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn language(mut self, language: &'static str) -> Self {
        self.language = Some(language);
        self
    }

    pub fn default_text(mut self, text: impl Into<String>) -> Self {
        self.default = Some(text.into());
        self
    }

    pub fn validate(mut self, validate: impl Fn(String, &App) -> CoreTask<()> + 'static) -> Self {
        self.validate = Some(Box::new(validate));
        self
    }

    /// 保存（通过校验之后）
    pub fn on_save(mut self, apply: impl Fn(String, &mut App) + 'static) -> Self {
        self.apply = Some(Box::new(apply));
        self
    }

    /// 底部左侧的按钮，用编辑框当前的内容做别的事（例如脚本试运行）。返回的任务完成前按钮显示加载中。
    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        icon: Lucide,
        run: impl Fn(String, &mut Window, &mut App) -> Task<()> + 'static,
    ) -> Self {
        self.action = Some((label.into(), icon, Rc::new(run)));
        self
    }

    pub fn presets(mut self, presets: Vec<Preset>) -> Self {
        self.presets = presets;
        self
    }

    /// 编辑整个文件用的大对话框
    pub fn large(mut self) -> Self {
        self.large = true;
        self
    }

    /// 只查看：没有保存，回车关闭
    pub fn readonly(mut self) -> Self {
        self.readonly = true;
        self
    }

    pub fn open(self, window: &mut Window, cx: &mut App) {
        let title = self.title.clone();
        let width = if self.large { LARGE_WIDTH } else { DIALOG_WIDTH };
        let radial = RadialDialog::new();
        let view = cx.new(|cx| DialogView::new(self, radial.clone(), window, cx));
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                view.read(cx).editor.focus_handle(cx).focus(window, cx);
            }
            let view_ok = view.clone();
            radial
                .apply(dialog, width, window, cx)
                .title(title.clone())
                .overlay_closable(false)
                // 编辑框之外按回车也是保存，不直接关闭
                .on_ok(move |_, window, cx| {
                    view_ok.update(cx, |view, cx| view.save(window, cx));
                    false
                })
                .child(view.clone())
        });
    }
}

struct DialogView {
    editor: Entity<EditorState>,
    hint: Option<SharedString>,
    default: Option<SharedString>,
    validate: Option<Rc<Validate>>,
    apply: Option<Rc<Apply>>,
    action: Option<(SharedString, Lucide, Action)>,
    presets: Vec<Preset>,
    saving: Option<Task<()>>,
    running: Option<Task<()>>,
    error: Option<SharedString>,
    large: bool,
    readonly: bool,
    /// 大文件只读，点击“仍要编辑”后解除
    locked: bool,
    radial: RadialDialog,
}

impl DialogView {
    fn new(options: TextDialog, radial: RadialDialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let locked = !options.readonly && options.text.len() > READONLY_BYTES;
        let editor = cx.new(|cx| {
            let state =
                EditorState::new(window, cx).line_number(options.language.is_some()).default_value(options.text);
            match options.language {
                Some(language) => state.language(language),
                None => state,
            }
        });
        Self {
            editor,
            hint: options.hint,
            default: options.default.map(SharedString::from),
            validate: options.validate.map(Rc::new),
            apply: options.apply.map(Rc::new),
            action: options.action,
            presets: options.presets,
            saving: None,
            running: None,
            error: None,
            large: options.large,
            readonly: options.readonly,
            locked,
            radial,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        self.radial.close(window, cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.readonly {
            self.close(window, cx);
            return;
        }
        if self.saving.is_some() || self.locked {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let apply = self.apply.clone();
        let Some(validate) = self.validate.clone() else {
            if let Some(apply) = apply {
                apply(text, cx);
            }
            self.close(window, cx);
            return;
        };
        let task = validate(text.clone(), cx);
        self.error = None;
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = None;
                cx.notify();
                match result {
                    Ok(()) => {
                        if let Some(apply) = apply {
                            apply(text, cx);
                        }
                        this.close(window, cx);
                    }
                    Err(e) => this.error = Some(e.detail.into()),
                }
            });
        }));
        cx.notify();
    }

    fn run_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, _, run)) = self.action.clone().filter(|_| self.running.is_none()) else { return };
        let task = run(self.editor.read(cx).value().to_string(), window, cx);
        self.running = Some(cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn add_preset(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preset) = self.presets.get(ix).filter(|_| !self.locked) else { return };
        let mut text = self.editor.read(cx).value().to_string();
        let present: Vec<String> = text.lines().map(|l| l.trim().to_owned()).collect();
        for line in &preset.lines {
            if present.contains(line) {
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
        }
        self.editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        cx.notify();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.default.clone().filter(|_| !self.locked) else { return };
        self.editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.error = None;
        cx.notify();
    }
}

impl Render for DialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let saving = self.saving.is_some();
        let locked = self.locked;
        let height = if self.large {
            let viewport: f32 = window.viewport_size().height.into();
            (viewport - LARGE_CHROME).clamp(LARGE_EDITOR_HEIGHT.0, LARGE_EDITOR_HEIGHT.1)
        } else {
            EDITOR_HEIGHT
        };
        let footer = DialogFooter::new()
            .when(self.default.is_some() && !self.readonly, |this| {
                this.child(
                    Button::new("reset")
                        .ghost()
                        .label(SharedString::from(t!("common.reset_default")))
                        .disabled(saving || locked)
                        .when(!(saving || locked), |this| this.cursor_pointer())
                        .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                )
            })
            .when_some(self.action.clone(), |this, (label, icon, _)| {
                let running = self.running.is_some();
                this.child(
                    Button::new("action")
                        .ghost()
                        .icon(Icon::from(icon))
                        .label(label)
                        .loading(running)
                        .when(!running, |this| this.cursor_pointer())
                        .on_click(cx.listener(|this, _, window, cx| this.run_action(window, cx))),
                )
            })
            .child(div().flex_1())
            .when(self.readonly, |this| {
                this.child(
                    Button::new("close")
                        .primary()
                        .cursor_pointer()
                        .label(SharedString::from(t!("common.close")))
                        .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                )
            })
            .when(!self.readonly, |this| {
                this.child(
                    Button::new("cancel")
                        .cursor_pointer()
                        .label(SharedString::from(t!("common.cancel")))
                        .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                )
                .child(
                    Button::new("save")
                        .primary()
                        .label(SharedString::from(t!("common.save")))
                        .loading(saving)
                        .disabled(saving || locked)
                        .when(!(saving || locked), |this| this.cursor_pointer())
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
            });
        v_flex()
            .gap_3()
            .when_some(self.hint.clone(), |this, hint| {
                this.child(div().text_sm().text_color(theme.muted_foreground).child(hint))
            })
            .when(!self.presets.is_empty() && !self.readonly, |this| {
                let buttons = self.presets.iter().enumerate().map(|(ix, preset)| {
                    Button::new(("preset", ix))
                        .xsmall()
                        .outline()
                        .icon(Icon::from(Lucide::Plus))
                        .label(preset.label.clone())
                        .tooltip(SharedString::from(preset.lines.join("\n")))
                        .disabled(saving || locked)
                        .when(!(saving || locked), |this| this.cursor_pointer())
                        .on_click(cx.listener(move |this, _, window, cx| this.add_preset(ix, window, cx)))
                });
                this.child(h_flex().gap_2().flex_wrap().children(buttons))
            })
            .when(locked, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.warning)
                        .child(div().flex_1().child(SharedString::from(t!("editor.large_readonly"))))
                        .child(
                            Button::new("unlock")
                                .small()
                                .cursor_pointer()
                                .label(SharedString::from(t!("editor.edit_anyway")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.locked = false;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(Editor::new(&self.editor).readonly(locked || self.readonly).h(px(height)))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(footer)
    }
}
