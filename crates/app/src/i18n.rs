//! 界面语言：设置里没有指定时跟随系统，只区分简体中文和英文

/// 支持的语言，`(代码, 显示名)`
pub const LANGUAGES: [(&str, &str); 2] = [("en", "English"), ("zh-CN", "简体中文")];

/// 设置中的语言（`None` 表示跟随系统）对应的界面语言
pub fn resolve(language: Option<&str>) -> &'static str {
    let requested = match language {
        Some(language) => language.to_owned(),
        None => sys_locale::get_locale().unwrap_or_default(),
    };
    if requested.to_ascii_lowercase().starts_with("zh") { "zh-CN" } else { "en" }
}

pub fn apply(language: Option<&str>) {
    let locale = resolve(language);
    if *rust_i18n::locale() != *locale {
        tracing::info!(locale, "switching the interface language");
        rust_i18n::set_locale(locale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_languages() {
        assert_eq!(resolve(Some("zh-CN")), "zh-CN");
        assert_eq!(resolve(Some("zh-TW")), "zh-CN");
        assert_eq!(resolve(Some("en")), "en");
        assert_eq!(resolve(Some("fr")), "en");
    }
}
