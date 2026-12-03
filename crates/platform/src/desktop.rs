//! freedesktop 的 `.desktop` 文件：开机自启和“集成到桌面”共用

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Exec 键中的一个参数：按 Desktop Entry Specification 加引号，再做字符串层面的转义
pub(crate) fn exec_arg(arg: &str) -> String {
    let plain = !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+,=:@".contains(c));
    let quoted = if plain {
        arg.to_string()
    } else {
        let mut s = String::with_capacity(arg.len() + 2);
        s.push('"');
        for c in arg.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                s.push('\\');
            }
            s.push(c);
        }
        s.push('"');
        s
    };
    quoted.replace('\\', "\\\\").replace('\n', "\\n").replace('%', "%%")
}

/// 只有 `[Desktop Entry]` 一组的文件内容
pub(crate) fn render(entries: &[(&str, &str)]) -> String {
    let mut text = String::from("[Desktop Entry]\n");
    for (key, value) in entries {
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    text
}

/// `[Desktop Entry]` 组中某个键的值
pub(crate) fn get<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim());
        }
    }
    None
}

/// 先写临时文件再改名，读的一方不会看到写了一半的内容
pub(crate) fn write_file(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, contents)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// `$XDG_DATA_DIRS`，未设置时按规范取默认值
pub(crate) fn system_data_dirs() -> Vec<PathBuf> {
    match std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty()) {
        Some(dirs) => std::env::split_paths(&dirs).collect(),
        None => vec!["/usr/local/share".into(), "/usr/share".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_quoting() {
        assert_eq!(exec_arg("/usr/bin/clash-master"), "/usr/bin/clash-master");
        assert_eq!(exec_arg("/home/u/My Apps/a.AppImage"), r#""/home/u/My Apps/a.AppImage""#);
        // 引号内的 \ 先变成 \\，字符串层面再翻倍
        assert_eq!(exec_arg(r"/a\b$c"), r#""/a\\\\b\\$c""#);
        assert_eq!(exec_arg("/a%b"), r#""/a%%b""#);
    }

    #[test]
    fn reads_the_main_group() {
        let text = "# comment\n[Desktop Entry]\nName=A\nExec = a --silent\n[Desktop Action x]\nHidden=true\n";
        assert_eq!(get(text, "Exec"), Some("a --silent"));
        assert_eq!(get(text, "Hidden"), None);
        assert_eq!(get(&render(&[("Type", "Application")]), "Type"), Some("Application"));
    }
}
