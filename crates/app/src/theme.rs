//! 主题的挑选和设置里叠加的外观：强调色、字体（docs/06-ui.md §7）

use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::OnceLock;

use cm_config::settings::GeneralSettings;
use gpui_kit::base::TypographyTokens;
use gpui_kit::component::{Colorize as _, ThemeConfig, ThemeMode, ThemeRegistry, try_parse_color};
use gpui_kit::{App, Hsla, Rgba, SharedString};

/// 强调色上的文字：白色或近黑色，取对比度高的
const LIGHT_TEXT: &str = "#FFFFFF";
const DARK_TEXT: &str = "#0A0A0A";

/// GPUI 自己解析的系统界面字体，不在已安装字体的列表里
const SYSTEM_UI_FONT: &str = ".SystemUIFont";

/// 可选的界面字号
pub const FONT_SIZES: RangeInclusive<u8> = 12..=20;

/// `mode` 可选的主题，内置的在前
pub fn choices(registry: &ThemeRegistry, mode: ThemeMode) -> Vec<Rc<ThemeConfig>> {
    registry.sorted_themes().into_iter().filter(|t| t.mode == mode).cloned().collect()
}

/// 应用默认主题色：与程序图标的粉色（`cm_platform::icon::APP_COLOR`）一致
pub fn default_accent() -> Hsla {
    let [r, g, b] = cm_platform::icon::APP_COLOR;
    Rgba { r: f32::from(r) / 255., g: f32::from(g) / 255., b: f32::from(b) / 255., a: 1. }.into()
}

/// 设置里选的主题，找不到或深浅不符时用内置的
pub fn selected(registry: &ThemeRegistry, name: Option<&str>, mode: ThemeMode) -> Rc<ThemeConfig> {
    let found = name.and_then(|name| registry.themes().get(name)).filter(|t| t.mode == mode);
    let default = if mode.is_dark() { registry.default_dark_theme() } else { registry.default_light_theme() };
    found.unwrap_or(default).clone()
}

/// 该主题是否是 GPUI Kit 内置默认主题
pub fn is_default_theme(registry: &ThemeRegistry, config: &ThemeConfig, mode: ThemeMode) -> bool {
    let default = if mode.is_dark() { registry.default_dark_theme() } else { registry.default_light_theme() };
    config.name == default.name
}

/// 设置里叠加在主题上的部分
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overrides {
    pub accent: Option<Hsla>,
    pub font_family: Option<String>,
    pub mono_font_family: Option<String>,
    pub font_size: Option<u8>,
}

impl Overrides {
    pub fn of(general: &GeneralSettings) -> Self {
        Self {
            accent: parse_accent(general.accent_color.as_deref()),
            font_family: general.font_family.clone(),
            mono_font_family: general.mono_font_family.clone(),
            font_size: general.font_size.filter(|size| FONT_SIZES.contains(size)),
        }
    }
}

/// 已安装的字体，按名字排序。只在第一次用到时列一次，运行中新装的字体重启后才有
pub fn installed_fonts(cx: &App) -> &'static [String] {
    static FONTS: OnceLock<Vec<String>> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut fonts = cx.text_system().all_font_names();
        fonts.sort_by_cached_key(|name| name.to_lowercase());
        fonts.dedup();
        fonts
    })
}

/// 叠加设置后的主题。
///
/// 字体总是写全，因为 GPUI Kit 只应用主题里写了的字体，没写的沿用上一个主题的。
/// 没安装的字体不用，GPUI 排版时找不到字体会崩溃。
pub fn customize(config: &ThemeConfig, overrides: &Overrides, installed: &[String]) -> ThemeConfig {
    let mut config = config.clone();
    if let Some(accent) = overrides.accent {
        set_accent(&mut config, accent);
    }
    let defaults = TypographyTokens::default();
    let usable = |name: &SharedString| name == SYSTEM_UI_FONT || installed.iter().any(|f| f == name.as_ref());
    let family = |chosen: &Option<String>, theme: &Option<SharedString>, default: SharedString| {
        let chosen = chosen.clone().map(SharedString::from);
        chosen.into_iter().chain(theme.clone()).find(usable).unwrap_or(default)
    };
    config.font_family = Some(family(&overrides.font_family, &config.font_family, defaults.sans));
    config.mono_font_family = Some(family(&overrides.mono_font_family, &config.mono_font_family, defaults.mono));
    let theme_size = config.font_size.filter(|s| *s > 0.).unwrap_or(f32::from(defaults.md.size));
    let size = overrides.font_size.map_or(theme_size, f32::from);
    // 等宽字体的字号是绝对的，跟着界面字号等比缩放
    let mono_size = config.mono_font_size.unwrap_or(f32::from(defaults.mono_md.size));
    config.font_size = Some(size);
    config.mono_font_size = Some(mono_size * size / theme_size);
    config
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
fn set_accent(config: &mut ThemeConfig, accent: Hsla) {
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
}

/// 感知明度阈值：高于该值的浅色背景用深色文字，其余（含粉色、天蓝、橙色、翠绿等高饱和主色）统一用纯白文字。
/// 相比单纯按 WCAG 2.x 对比度二选一（阈值仅 ~0.179），更符合现代 UI 的视觉可读性。
const DARK_TEXT_LUMINANCE_THRESHOLD: f32 = 0.45;

fn text_on(background: Hsla) -> &'static str {
    if luminance(background) > DARK_TEXT_LUMINANCE_THRESHOLD { DARK_TEXT } else { LIGHT_TEXT }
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
    fn default_accent_matches_app_icon() {
        assert_eq!(accent_text(default_accent()), "#EC4899");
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
        for hex in ["#EC4899", "#2563EB", "#0EA5E9", "#F97316", "#059669", "#171717"] {
            assert_eq!(text_on(color(hex)), LIGHT_TEXT, "{hex}");
        }
        for hex in ["#FACC15", "#FBCFE8", "#FAFAFA"] {
            assert_eq!(text_on(color(hex)), DARK_TEXT, "{hex}");
        }
    }

    #[test]
    fn accent_replaces_primary_and_what_follows_it() {
        let mut config = ThemeConfig::default();
        config.colors.primary = Some("#171717".into());
        config.colors.primary_hover = Some("#262626".into());
        config.colors.progress_bar = Some("#171717".into());
        config.colors.danger = Some("#DC2626".into());
        let accent = color("#2563EB");
        let overrides = Overrides { accent: Some(accent), ..Default::default() };
        let config = customize(&config, &overrides, &[]);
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

    #[test]
    fn fonts_are_always_set_and_installed() {
        let installed = ["Noto Sans".to_owned(), "Fira Code".to_owned()];
        let defaults = TypographyTokens::default();
        let mut themed = ThemeConfig::default();
        themed.font_family = Some("Missing Sans".into());
        themed.mono_font_family = Some("Fira Code".into());
        themed.font_size = Some(14.);
        themed.mono_font_size = Some(12.);

        // 主题里装了的字体照用，没装的换成默认的
        let config = customize(&themed, &Overrides::default(), &installed);
        assert_eq!(config.font_family, Some(defaults.sans.clone()));
        assert_eq!(config.mono_font_family.as_deref(), Some("Fira Code"));
        assert_eq!((config.font_size, config.mono_font_size), (Some(14.), Some(12.)));
        // 主题没写的写上默认值，免得沿用上一个主题的
        let config = customize(&ThemeConfig::default(), &Overrides::default(), &installed);
        assert_eq!(config.mono_font_family, Some(defaults.mono.clone()));
        assert_eq!((config.font_size, config.mono_font_size), (Some(16.), Some(13.)));

        // 设置优先，但没装的不用；等宽字体的字号等比缩放
        let mut general = GeneralSettings {
            font_family: Some("Noto Sans".into()),
            mono_font_family: Some("Gone Mono".into()),
            font_size: Some(21),
            ..Default::default()
        };
        assert_eq!(Overrides::of(&general).font_size, None);
        general.font_size = Some(*FONT_SIZES.end());
        let config = customize(&themed, &Overrides::of(&general), &installed);
        assert_eq!(config.font_family.as_deref(), Some("Noto Sans"));
        assert_eq!(config.mono_font_family.as_deref(), Some("Fira Code"));
        assert_eq!((config.font_size, config.mono_font_size), (Some(20.), Some(12. * 20. / 14.)));
    }

    #[test]
    fn loads_themes_imported_from_cvr() {
        use cm_config::cvr::{self, Current, Source};
        use gpui_kit::component::ThemeSet;

        let verge =
            cm_config::yaml::parse_mapping("theme_setting: { primary_text: '#1c1917', success_color: '#15803d' }");
        let source = Source { verge: verge.unwrap(), ..Default::default() };
        let (settings, base, dns, profiles) = Default::default();
        let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &profiles };
        let plan = cvr::plan(&source, current, &|_| true, &|_| None);
        let set: ThemeSet = serde_json::from_str(&plan.theme.unwrap()).unwrap();
        let general = plan.settings.unwrap().general;
        let chosen = |name: Option<String>, mode: ThemeMode| {
            let found = set.themes.iter().find(|t| Some(t.name.as_ref()) == name.as_deref()).unwrap();
            assert_eq!(found.mode, mode);
            Rc::new(found.clone())
        };

        let mut theme = Theme::default();
        theme.apply_config(&chosen(general.light_theme, ThemeMode::Light));
        assert_eq!((theme.foreground, theme.success), (color("#1C1917"), color("#15803D")));
        theme.apply_config(&chosen(general.dark_theme, ThemeMode::Dark));
        assert_eq!(theme.success, color("#15803D"));
        assert_ne!(theme.foreground, color("#1C1917"), "text colors stay light-only");
    }
}
