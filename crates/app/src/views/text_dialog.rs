//! 在对话框里编辑较长的文本（PAC 脚本、绕过列表等，docs/06-ui.md §5）。可以在保存前异步校验，
//! 校验失败时对话框保持打开，错误显示在编辑框下面。

use std::cell::Cell;
use std::rc::Rc;

use cg_core::CoreTask;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, WindowExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window, div, px,
};
use rust_i18n::t;

const DIALOG_WIDTH: f32 = 720.;
const EDITOR_HEIGHT: f32 = 360.;

type Validate = Box<dyn Fn(String, &App) -> CoreTask<()>>;
type Apply = Box<dyn Fn(String, &mut App)>;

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
}

impl TextDialog {
    pub fn new(title: impl Into<SharedString>, text: String) -> Self {
        Self { title: title.into(), hint: None, language: None, text, default: None, validate: None, apply: None }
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

    pub fn open(self, window: &mut Window, cx: &mut App) {
        let title = self.title.clone();
        let view = cx.new(|cx| DialogView::new(self, window, cx));
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                view.read(cx).editor.focus_handle(cx).focus(window, cx);
            }
            let view_ok = view.clone();
            dialog
                .title(title.clone())
                .w(px(DIALOG_WIDTH))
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
    saving: Option<Task<()>>,
    error: Option<SharedString>,
}

impl DialogView {
    fn new(options: TextDialog, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
            saving: None,
            error: None,
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let apply = self.apply.clone();
        let Some(validate) = self.validate.clone() else {
            if let Some(apply) = apply {
                apply(text, cx);
            }
            window.close_dialog(cx);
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
                        window.close_dialog(cx);
                    }
                    Err(e) => this.error = Some(e.detail.into()),
                }
            });
        }));
        cx.notify();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.default.clone() else { return };
        self.editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.error = None;
        cx.notify();
    }
}

impl Render for DialogView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let saving = self.saving.is_some();
        let footer = DialogFooter::new()
            .when(self.default.is_some(), |this| {
                this.child(
                    Button::new("reset")
                        .ghost()
                        .label(SharedString::from(t!("common.reset_default")))
                        .disabled(saving)
                        .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                )
                .child(div().flex_1())
            })
            .child(
                Button::new("cancel")
                    .label(SharedString::from(t!("common.cancel")))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("save")
                    .primary()
                    .label(SharedString::from(t!("common.save")))
                    .loading(saving)
                    .disabled(saving)
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            );
        v_flex()
            .gap_3()
            .when_some(self.hint.clone(), |this, hint| {
                this.child(div().text_sm().text_color(theme.muted_foreground).child(hint))
            })
            .child(Editor::new(&self.editor).h(px(EDITOR_HEIGHT)))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .child(footer)
    }
}
