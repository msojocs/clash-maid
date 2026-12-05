//! 表格的列宽和隐藏的列，记在 state.yaml 里，下次打开时恢复（docs/06-ui.md §2）

use cm_config::state::TableLayout;
use cm_core::AppCore;
use gpui_kit::{Pixels, px};

pub struct TableColumns {
    core: AppCore,
    /// state.yaml 里的表格名
    table: &'static str,
    layout: TableLayout,
}

impl TableColumns {
    pub fn load(core: &AppCore, table: &'static str) -> Self {
        let layout = core.app_state().borrow().tables.get(table).cloned().unwrap_or_default();
        Self { core: core.clone(), table, layout }
    }

    /// 拖动调整过的宽度，没有调整过时为 `None`
    pub fn width(&self, key: &str) -> Option<Pixels> {
        self.layout.widths.get(key).map(|width| px(*width))
    }

    pub fn is_hidden(&self, key: &str) -> bool {
        self.layout.hidden.contains(key)
    }

    /// 都是默认的列宽，没有隐藏的列
    pub fn is_default(&self) -> bool {
        self.layout == TableLayout::default()
    }

    /// 表格拖动列宽后报告的宽度，`(key, 宽度, 默认宽度)`
    pub fn set_widths<'a>(&mut self, widths: impl IntoIterator<Item = (&'a str, Pixels, Pixels)>) {
        if apply_widths(&mut self.layout, widths) {
            self.save();
        }
    }

    pub fn set_hidden(&mut self, key: &str, hidden: bool) {
        let changed = if hidden { self.layout.hidden.insert(key.to_owned()) } else { self.layout.hidden.remove(key) };
        if changed {
            self.save();
        }
    }

    /// 恢复默认的列宽，显示所有的列
    pub fn reset(&mut self) {
        if !self.is_default() {
            self.layout = TableLayout::default();
            self.save();
        }
    }

    fn save(&self) {
        let (table, layout) = (self.table, self.layout.clone());
        self.core
            .update_state(move |state| {
                if layout == TableLayout::default() {
                    state.tables.remove(table);
                } else {
                    state.tables.insert(table.to_owned(), layout);
                }
            })
            .detach();
    }
}

/// 只记和默认宽度不同的列，取整到像素；返回是否有变化
fn apply_widths<'a>(layout: &mut TableLayout, widths: impl IntoIterator<Item = (&'a str, Pixels, Pixels)>) -> bool {
    let mut changed = false;
    for (key, width, default) in widths {
        let width = f32::from(width).round();
        let new = (width != f32::from(default).round()).then_some(width);
        let old = match new {
            Some(width) => layout.widths.insert(key.to_owned(), width),
            None => layout.widths.remove(key),
        };
        changed |= old != new;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_changed_widths() {
        let mut layout = TableLayout::default();
        assert!(!apply_widths(&mut layout, [("host", px(240.), px(240.)), ("rule", px(180.2), px(180.))]));
        assert!(layout.widths.is_empty());

        assert!(apply_widths(&mut layout, [("host", px(300.4), px(240.)), ("rule", px(180.), px(180.))]));
        assert_eq!(layout.widths.get("host"), Some(&300.));
        // 同样的宽度再报告一次
        assert!(!apply_widths(&mut layout, [("host", px(300.), px(240.))]));
        // 拖回默认宽度
        assert!(apply_widths(&mut layout, [("host", px(240.), px(240.))]));
        assert_eq!(layout, TableLayout::default());
    }
}
