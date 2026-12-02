//! 可视化编辑中新增和修改节点的表单（docs/05-profiles.md §7.2）：粘贴分享链接（每行一个），
//! 或者写节点的 YAML。修改已有节点时填入它的 YAML。

use cg_config::share_uri::{self, ShareUriError};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::{App, AppContext as _, Context, Entity, IntoElement, Render, SharedString, Window, px};
use rust_i18n::t;
use serde_yaml_ng::Value;

/// 编辑框的高度
pub const HEIGHT: f32 = 132.;

pub struct ProxyForm {
    editor: Entity<EditorState>,
}

impl ProxyForm {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("yaml")
                .line_number(false)
                .soft_wrap(true)
                .placeholder(t!("seq.proxy.placeholder"))
        });
        Self { editor }
    }

    /// 表单中的节点；不完整或格式不对时返回给用户看的错误
    pub fn values(&self, cx: &App) -> Result<Vec<Value>, SharedString> {
        parse(&self.editor.read(cx).value())
    }

    /// 修改已有节点：填入它的 YAML。不是映射的条目返回 false，只能编辑文本。
    pub fn load(&mut self, value: &Value, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !value.is_mapping() {
            return false;
        }
        let Ok(text) = serde_yaml_ng::to_string(value) else { return false };
        self.editor.update(cx, |state, cx| state.set_value(text, window, cx));
        true
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.set_value("", window, cx));
    }
}

impl Render for ProxyForm {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Editor::new(&self.editor).h(px(HEIGHT))
    }
}

/// 第一个非空行是分享链接时按行解析；否则按 YAML 解析，可以是一个节点、节点的列表，
/// 或者带 `proxies` 列表的配置片段
fn parse(text: &str) -> Result<Vec<Value>, SharedString> {
    let Some(first) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return Err(t!("seq.proxy.empty").into());
    };
    if share_uri::is_link(first) {
        let lines = text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty());
        return lines
            .map(|(n, line)| {
                let proxy = share_uri::parse(line.trim());
                proxy.map(Value::Mapping).map_err(|e| t!("seq.proxy.link_error", line = n + 1, error = link_error(e)))
            })
            .collect::<Result<_, _>>()
            .map_err(SharedString::from);
    }
    let value: Value = serde_yaml_ng::from_str(text).map_err(|e| t!("seq.proxy.yaml_error", error = e))?;
    let items = match value {
        Value::Sequence(items) => items,
        Value::Mapping(mut map) if !map.contains_key("name") => match map.remove("proxies") {
            Some(Value::Sequence(items)) => items,
            _ => return Err(t!("seq.proxy.not_proxy", n = 1).into()),
        },
        value => vec![value],
    };
    if items.is_empty() {
        return Err(t!("seq.proxy.empty").into());
    }
    for (n, item) in items.iter().enumerate() {
        let text = |key| item.get(key).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        if !(text("name") && text("type")) {
            return Err(t!("seq.proxy.not_proxy", n = n + 1).into());
        }
    }
    Ok(items)
}

fn link_error(error: ShareUriError) -> String {
    match error {
        ShareUriError::Scheme(scheme) => t!("seq.proxy.link.scheme", scheme = scheme),
        ShareUriError::NotLink => t!("seq.proxy.link.not_link"),
        ShareUriError::Missing(what) => t!("seq.proxy.link.missing", what = what),
        ShareUriError::Port(port) => t!("seq.proxy.link.port", port = port),
        ShareUriError::Invalid(what) => t!("seq.proxy.link.invalid", what = what),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        let proxies = parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        proxies.iter().map(|p| p["name"].as_str().unwrap().to_owned()).collect()
    }

    fn error(text: &str) -> String {
        parse(text).unwrap_err().to_string()
    }

    #[test]
    fn links_and_yaml() {
        assert_eq!(names("\n trojan://a@x.example:1#one\n\nhttp://y.example:2 \n"), ["one", "y.example:2"]);
        assert_eq!(names("name: a\ntype: direct"), ["a"]);
        assert_eq!(names("- {name: a, type: ss}\n- {name: b, type: http}"), ["a", "b"]);
        assert_eq!(names("proxies:\n  - {name: c, type: socks5}\nrules: []"), ["c"]);
    }

    #[test]
    fn errors() {
        let not_link = t!("seq.proxy.link.not_link");
        assert_eq!(error("trojan://a@x.example:1\n\nname: a"), t!("seq.proxy.link_error", line = 3, error = not_link));
        assert_eq!(error(" \n"), t!("seq.proxy.empty"));
        assert_eq!(error("[]"), t!("seq.proxy.empty"));
        assert_eq!(error("- {name: a, type: ss}\n- {name: b}"), t!("seq.proxy.not_proxy", n = 2));
        assert_eq!(error("rules: []"), t!("seq.proxy.not_proxy", n = 1));
        assert_eq!(error("plain text"), t!("seq.proxy.not_proxy", n = 1));
        assert!(error("name: [a").starts_with(&*t!("seq.proxy.yaml_error", error = "")));
    }
}
