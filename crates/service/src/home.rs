//! 所有者工作目录（docs/03-service.md §4 第 2 条、§8 BundleWriter）：只接受内容，不接受路径。
//!
//! 工作目录里还有内核自己的 cache.db、geo 数据和下载的 provider，不能整体替换，所以 bundle 中的
//! 文件逐个原子替换，配置文件最后写。目录归服务所有，普通用户无法在里面放符号链接，写入时仍逐级检查。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cg_service_ipc::RuntimeBundle;
use cg_service_ipc::bundle::{self, BundleError};

use crate::fsutil;
use crate::layout::Layout;
use crate::users::UserId;

/// 安装时随服务复制的 geo 数据
pub const GEO_FILES: &[&str] = &["Country.mmdb", "geoip.metadb", "ASN.mmdb", "GeoIP.dat", "GeoSite.dat"];
pub const CONFIG: &str = "config.yaml";
pub const CHECK: &str = "check.yaml";

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error(transparent)]
    Invalid(BundleError),
    #[error(transparent)]
    Io(io::Error),
}

/// 创建所有者的工作目录；第一次创建时复制 geo 数据，避免内核启动时去下载
pub fn prepare(layout: &Layout, user: &UserId) -> io::Result<PathBuf> {
    fsutil::create_dir(&layout.state, 0o700)?;
    fsutil::create_dir(&layout.state.join("owners"), 0o700)?;
    let home = layout.owner_home(user);
    fsutil::create_dir(&home, 0o700)?;
    for name in GEO_FILES {
        let (from, to) = (layout.geo().join(name), home.join(name));
        if from.is_file() && fs::symlink_metadata(&to).is_err() {
            let data = fs::read(&from)?;
            fsutil::write_atomic(&to, &data, 0o600)?;
        }
    }
    Ok(home)
}

/// 写入 bundle，配置写成 `config_name`（`check.yaml` 或 `config.yaml`），返回配置的路径
pub fn write(home: &Path, bundle: &RuntimeBundle, config_name: &str) -> Result<PathBuf, WriteError> {
    bundle::validate(bundle).map_err(WriteError::Invalid)?;
    for file in &bundle.files {
        let rel = Path::new(&file.path);
        if let Some(parent) = rel.parent() {
            fsutil::create_subdirs(home, parent, 0o700).map_err(WriteError::Io)?;
        }
        let target = home.join(rel);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => {
                return Err(WriteError::Invalid(BundleError::InvalidPath(file.path.clone())));
            }
            Ok(_) if file.seed => continue,
            _ => {}
        }
        fsutil::write_atomic(&target, &file.content, 0o600).map_err(WriteError::Io)?;
    }
    let config = home.join(config_name);
    fsutil::write_atomic(&config, &bundle.config_yaml, 0o600).map_err(WriteError::Io)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use cg_service_ipc::BundleFile;

    use super::*;

    fn file(path: &str, content: &str, seed: bool) -> BundleFile {
        BundleFile { path: path.into(), content: content.as_bytes().to_vec(), seed }
    }

    #[test]
    fn writes_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(dir.path());
        fsutil::create_dir(&layout.geo(), 0o700).unwrap();
        fs::write(layout.geo().join("GeoIP.dat"), "geo").unwrap();
        let user = UserId::parse(if cfg!(windows) { "S-1-5-21-1-2-3-1000" } else { "1000" }).unwrap();
        let home = prepare(&layout, &user).unwrap();
        assert_eq!(fs::read_to_string(home.join("GeoIP.dat")).unwrap(), "geo");

        let bundle = RuntimeBundle {
            config_yaml: b"mode: rule\n".to_vec(),
            files: vec![file("providers/a.yaml", "a1", false), file("providers/http.yaml", "old", true)],
        };
        let config = write(&home, &bundle, CHECK).unwrap();
        assert_eq!(config, home.join(CHECK));
        assert_eq!(fs::read_to_string(&config).unwrap(), "mode: rule\n");
        assert_eq!(fs::read_to_string(home.join("providers/http.yaml")).unwrap(), "old");

        // 内核运行中更新了 http provider；种子文件不覆盖它，普通文件照常替换
        fs::write(home.join("providers/http.yaml"), "new").unwrap();
        let bundle = RuntimeBundle {
            config_yaml: b"mode: global\n".to_vec(),
            files: vec![file("providers/a.yaml", "a2", false), file("providers/http.yaml", "old", true)],
        };
        write(&home, &bundle, CONFIG).unwrap();
        assert_eq!(fs::read_to_string(home.join("providers/a.yaml")).unwrap(), "a2");
        assert_eq!(fs::read_to_string(home.join("providers/http.yaml")).unwrap(), "new");
        assert_eq!(fs::read_to_string(home.join(CONFIG)).unwrap(), "mode: global\n");
    }

    #[test]
    fn rejects_bad_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = RuntimeBundle { config_yaml: vec![], files: vec![file("../x", "", false)] };
        assert!(matches!(write(dir.path(), &bundle, CHECK), Err(WriteError::Invalid(_))));
        assert!(!dir.path().join(CHECK).exists());

        fs::create_dir(dir.path().join("d")).unwrap();
        let bundle = RuntimeBundle { config_yaml: vec![], files: vec![file("d", "", false)] };
        assert!(matches!(write(dir.path(), &bundle, CHECK), Err(WriteError::Invalid(_))));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("providers")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("f"), dir.path().join("f")).unwrap();
        let bundle = RuntimeBundle { config_yaml: vec![], files: vec![file("providers/a", "x", false)] };
        assert!(matches!(write(dir.path(), &bundle, CHECK), Err(WriteError::Io(_))));
        // 已有的符号链接文件被替换成普通文件，不会写到链接指向的地方
        let bundle = RuntimeBundle { config_yaml: vec![], files: vec![file("f", "x", false)] };
        write(dir.path(), &bundle, CHECK).unwrap();
        assert!(!outside.path().join("f").exists());
        assert!(!fs::symlink_metadata(dir.path().join("f")).unwrap().is_symlink());
    }
}
