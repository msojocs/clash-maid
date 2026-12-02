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

    /// 每条文本都有所有语言的翻译，并且用到的参数相同
    #[test]
    fn translations_are_complete() {
        fn params(text: &str) -> std::collections::BTreeSet<&str> {
            text.split("%{").skip(1).filter_map(|s| s.split_once('}').map(|(name, _)| name)).collect()
        }
        fn walk(path: &str, value: &serde_yaml_ng::Value, missing: &mut Vec<String>) {
            let Some(map) = value.as_mapping() else { return };
            if LANGUAGES.iter().any(|(code, _)| map.contains_key(*code)) {
                let texts: Vec<_> = LANGUAGES.iter().map(|(code, _)| map.get(*code).and_then(|v| v.as_str())).collect();
                for ((code, _), text) in LANGUAGES.iter().zip(&texts) {
                    match text {
                        Some(text) if !text.is_empty() && params(text) == params(texts[0].unwrap_or_default()) => {}
                        _ => missing.push(format!("{path} ({code})")),
                    }
                }
                return;
            }
            for (key, value) in map {
                let key = key.as_str().unwrap_or_default();
                walk(&format!("{path}.{key}"), value, missing);
            }
        }
        let text = include_str!("../locales/app.yml");
        let root: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).unwrap();
        let mut missing = Vec::new();
        walk("", &root, &mut missing);
        assert!(missing.is_empty(), "{missing:#?}");
    }
}
