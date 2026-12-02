//! bundle 的校验规则（docs/03-service.md §4 第 2 条）；客户端先查一遍，服务收到后以自己的结果为准

use std::collections::HashSet;

use crate::proto::RuntimeBundle;

pub const MAX_BUNDLE: u64 = 64 << 20;
/// 服务写入的配置文件名，bundle 不能占用
pub const RESERVED: &[&str] = &["config.yaml", "check.yaml"];
const MAX_PATH: usize = 255;
const MAX_FILES: usize = 4096;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("the bundle is {size} bytes, over the {MAX_BUNDLE} byte limit")]
    TooLarge { size: u64 },
    #[error("the bundle has more than {MAX_FILES} files")]
    TooManyFiles,
    #[error("invalid file path {0:?}")]
    InvalidPath(String),
    #[error("duplicate file path {0:?}")]
    Duplicate(String),
}

pub fn validate(bundle: &RuntimeBundle) -> Result<(), BundleError> {
    let size = bundle.size();
    if size > MAX_BUNDLE {
        return Err(BundleError::TooLarge { size });
    }
    if bundle.files.len() > MAX_FILES {
        return Err(BundleError::TooManyFiles);
    }
    let mut seen = HashSet::new();
    for file in &bundle.files {
        if !is_valid_path(&file.path) {
            return Err(BundleError::InvalidPath(file.path.clone()));
        }
        // Windows 和部分 Linux 文件系统不区分大小写
        if !seen.insert(file.path.to_lowercase()) {
            return Err(BundleError::Duplicate(file.path.clone()));
        }
    }
    // 一个文件名同时是另一个文件的目录也不行
    for file in &bundle.files {
        let lower = file.path.to_lowercase();
        let mut prefix = lower.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if seen.contains(parent) {
                return Err(BundleError::InvalidPath(file.path.clone()));
            }
            prefix = parent;
        }
    }
    Ok(())
}

/// 只允许 `a/b.yaml` 这样的相对路径：每段都是普通文件名，没有 `.`、`..`、盘符、反斜杠和控制字符
pub fn is_valid_path(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_PATH || RESERVED.iter().any(|r| path.eq_ignore_ascii_case(r)) {
        return false;
    }
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            // Windows 会去掉结尾的点和空格，`a.` 与 `a` 是同一个文件
            && !segment.ends_with(['.', ' '])
            && !segment.chars().any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            && !is_dos_device(segment)
    })
}

fn is_dos_device(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or_default().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::BundleFile;

    fn bundle(paths: &[&str]) -> RuntimeBundle {
        let files =
            paths.iter().map(|p| BundleFile { path: (*p).to_owned(), content: b"x".to_vec(), seed: false }).collect();
        RuntimeBundle { config_yaml: b"{}".to_vec(), files }
    }

    #[test]
    fn accepts_relative_paths() {
        assert_eq!(validate(&bundle(&["providers/a1b2.yaml", "files/id_ed25519", "ruleset/x.mrs"])), Ok(()));
        assert_eq!(validate(&bundle(&[])), Ok(()));
    }

    #[test]
    fn rejects_escaping_paths() {
        for path in [
            "",
            "/etc/shadow",
            "../x",
            "a/../../x",
            "a/./b",
            "a//b",
            "a/",
            "C:/Windows/x",
            "C:x",
            "a\\..\\..\\x",
            "\\\\server\\share",
            "a/b\0",
            "a/b\n",
            "config.yaml",
            "Config.YAML",
            "check.yaml",
            "nul",
            "a/COM1.txt",
            "lpt9",
            "a.",
            "a /b",
        ] {
            assert!(!is_valid_path(path), "{path:?}");
            assert_eq!(validate(&bundle(&[path])), Err(BundleError::InvalidPath(path.to_owned())), "{path:?}");
        }
        assert!(!is_valid_path(&"a".repeat(MAX_PATH + 1)));
        assert!(is_valid_path("com10/console.yaml"));
    }

    #[test]
    fn rejects_conflicting_paths() {
        assert_eq!(validate(&bundle(&["a.yaml", "A.yaml"])), Err(BundleError::Duplicate("A.yaml".into())));
        assert_eq!(validate(&bundle(&["a", "a/b"])), Err(BundleError::InvalidPath("a/b".into())));
        assert_eq!(validate(&bundle(&["x/a/b", "X/A"])), Err(BundleError::InvalidPath("x/a/b".into())));
    }

    #[test]
    fn limits_size() {
        let mut big = bundle(&["a", "b"]);
        big.files[0].content = vec![0; (MAX_BUNDLE / 2) as usize];
        big.files[1].content = vec![0; (MAX_BUNDLE / 2) as usize];
        assert_eq!(validate(&big), Err(BundleError::TooLarge { size: MAX_BUNDLE + 2 }));
        let many: Vec<String> = (0..=MAX_FILES).map(|i| format!("f{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(validate(&bundle(&many)), Err(BundleError::TooManyFiles));
    }
}
