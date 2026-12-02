//! 主题的挑选和强调色（docs/06-ui.md §7）

use std::rc::Rc;

use gpui_kit::component::{Colorize as _, ThemeConfig, ThemeMode, ThemeRegistry, try_parse_color};
use gpui_kit::{Hsla, Rgba};

/// 强调色上的文字：白色或近黑色，取对比度高的
const LIGHT_TEXT: &str = "#FFFFFF";
const DARK_TEXT: &str = "#0A0A0A";

/// `mode` 可选的主题，内置的在前
pub fn choices(registry: &ThemeRegistry, mode: ThemeMode) -> Vec<Rc<ThemeConfig>> {
    registry.sorted_themes().into_iter().filter(|t| t.mode == mode).cloned().collect()
}

/// 设置里选的主题，找不到或深浅不符时用内置的
pub fn selected(registry: &ThemeRegistry, name: Option<&str>, mode: ThemeMode) -> Rc<ThemeConfig> {
    let found = name.and_then(|name| registry.themes().get(name)).filter(|t| t.mode == mode);
    let default = if mode.is_dark() { registry.default_dark_theme() } else { registry.default_light_theme() };
    found.unwrap_or(default).clone()
}

/// 设置里的强调色，写错了当作没有
pub fn parse_accent(text: Option<&str>) -> Option<Hsla> {
    text.and_then(|t| try_parse_color(t.trim()).ok()).map(|c| Hsla { a: 1., ..c })
}

/// 设置里保存的写法
pub fn accent_text(color: Hsla) -> String {
    Hsla { a: 1., ..color }.to_hex()
}

/// 把主色换成强调色。由主色推出来的悬停、按下、进度条、侧栏选中等颜色去掉，交给 GPUI Kit 重新推算
pub fn with_accent(config: &ThemeConfig, accent: Hsla) -> ThemeConfig {
    let mut config = config.clone();
    let colors = &mut config.colors;
    let hex = accent_text(accent);
    colors.primary = Some(hex.clone().into());
    colors.ring = Some(hex.into());
    colors.primary_foreground = Some(text_on(accent).into());
    for derived in [
        &mut colors.primary_hover,
        &mut colors.primary_active,
        &mut colors.button_primary,
        &mut colors.button_primary_hover,
        &mut colors.button_primary_active,
        &mut colors.button_primary_foreground,
        &mut colors.progress_bar,
        &mut colors.slider_bar,
        &mut colors.sidebar_primary,
        &mut colors.sidebar_primary_foreground,
    ] {
        *derived = None;
    }
    config
}

fn text_on(background: Hsla) -> &'static str {
    let ratio = |text: &str| try_parse_color(text).map(|t| contrast(background, t)).unwrap_or_default();
    if ratio(LIGHT_TEXT) >= ratio(DARK_TEXT) { LIGHT_TEXT } else { DARK_TEXT }
}

/// WCAG 的对比度
fn contrast(a: Hsla, b: Hsla) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn luminance(color: Hsla) -> f32 {
    let rgb = Rgba::from(color);
    let linear = |c: f32| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::Theme;

    use super::*;

    fn color(hex: &str) -> Hsla {
        try_parse_color(hex).unwrap()
    }

    #[test]
    fn parses_accents() {
        assert_eq!(parse_accent(Some(" #2563eb ")), Some(color("#2563EB")));
        // 不要透明度
        assert_eq!(parse_accent(Some("#2563eb80")).map(accent_text).as_deref(), Some("#2563EB"));
        assert_eq!(parse_accent(Some("blue?")), None);
        assert_eq!(parse_accent(None), None);
    }

    #[test]
    fn picks_readable_text() {
        assert_eq!(text_on(color("#2563EB")), LIGHT_TEXT);
        assert_eq!(text_on(color("#171717")), LIGHT_TEXT);
        assert_eq!(text_on(color("#FACC15")), DARK_TEXT);
        assert_eq!(text_on(color("#FAFAFA")), DARK_TEXT);
    }

    #[test]
    fn accent_replaces_primary_and_what_follows_it() {
        let mut config = ThemeConfig::default();
        config.colors.primary = Some("#171717".into());
        config.colors.primary_hover = Some("#262626".into());
        config.colors.progress_bar = Some("#171717".into());
        config.colors.danger = Some("#DC2626".into());
        let accent = color("#2563EB");
        let config = with_accent(&config, accent);
        assert_eq!(config.colors.primary_hover, None);
        assert_eq!(config.colors.danger.as_deref(), Some("#DC2626"));

        let mut theme = Theme::default();
        theme.apply_config(&Rc::new(config));
        assert_eq!(theme.primary, accent);
        assert_eq!(theme.progress_bar, accent);
        assert_eq!(theme.ring, accent);
        assert_eq!(theme.primary_foreground, color(LIGHT_TEXT));
        assert_ne!(theme.primary_hover, color("#262626"));
    }
}
