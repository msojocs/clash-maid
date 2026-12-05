//! 所有者工作目录（docs/03-service.md §4 第 2 条、§8 BundleWriter）：只接受内容，不接受路径。
//!
//! 工作目录里还有内核自己的 cache.db、geo 数据和下载的 provider，不能整体替换，所以 bundle 中的
//! 文件逐个原子替换，配置文件最后写。目录归服务所有，普通用户无法在里面放符号链接，写入时仍逐级检查。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cm_service_ipc::RuntimeBundle;
use cm_service_ipc::bundle::{self, BundleError};

use crate::fsutil;
use crate::layout::Layout;
use crate::users::{AllowedUsers, UserId};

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

/// 供 CheckConfig 使用的独立校验目录：建在所有者工作目录的 `.check-<id>` 下，
/// 硬链接/复制已有的 geo 数据，drop 时删除，不改动正在运行的配置与 provider 文件
pub struct CheckDir {
    path: PathBuf,
}

impl CheckDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CheckDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 在独立的临时目录中准备待校验的 bundle（不修改正式配置和运行中的 provider 缓存）
pub fn prepare_check(
    layout: &Layout,
    user: &UserId,
    bundle: &RuntimeBundle,
) -> Result<(CheckDir, PathBuf), WriteError> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    bundle::validate(bundle).map_err(WriteError::Invalid)?;
    let owner = prepare(layout, user).map_err(WriteError::Io)?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = owner.join(format!(".check-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fsutil::create_dir(&path, 0o700).map_err(WriteError::Io)?;
    let dir = CheckDir { path };
    for name in GEO_FILES {
        let from = owner.join(name);
        if from.is_file() {
            let to = dir.path().join(name);
            if fs::hard_link(&from, &to).is_err() {
                fs::copy(&from, &to).map_err(WriteError::Io)?;
            }
        }
    }
    let config = write(dir.path(), bundle, CHECK)?;
    Ok((dir, config))
}

/// 删除已不在授权名单中的用户留下的工作目录和控制器目录。服务启动时、内核运行之前调用；
/// 撤销授权（`deny-user`）时对方的内核可能还在运行，所以不在那时删除
pub fn prune(layout: &Layout) -> io::Result<()> {
    let users = AllowedUsers::load(&layout.allowed_users())?;
    let dirs = [
        layout.state.join("owners"),
        #[cfg(unix)]
        layout.run.join("owners"),
    ];
    for dir in dirs {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            // 不认识的名字不是服务创建的，不动它
            let Some(user) = entry.file_name().to_str().and_then(UserId::parse) else { continue };
            if !users.contains(&user) {
                tracing::info!(%user, "removing the files of a user who is no longer allowed");
                fs::remove_dir_all(entry.path())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use cm_service_ipc::BundleFile;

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

        // 独立校验目录复制 geo 数据、写入待校验 bundle，不改动正式文件和 provider，drop 时清理
        let draft = RuntimeBundle {
            config_yaml: b"mode: direct\n".to_vec(),
            files: vec![file("providers/a.yaml", "draft", false)],
        };
        let check_dir = {
            let (dir, config) = prepare_check(&layout, &user, &draft).unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), "mode: direct\n");
            assert_eq!(fs::read_to_string(dir.path().join("GeoIP.dat")).unwrap(), "geo");
            assert_eq!(fs::read_to_string(dir.path().join("providers/a.yaml")).unwrap(), "draft");
            assert_eq!(fs::read_to_string(home.join("providers/a.yaml")).unwrap(), "a2");
            assert_eq!(fs::read_to_string(home.join(CONFIG)).unwrap(), "mode: global\n");
            dir.path().to_owned()
        };
        assert!(!check_dir.exists());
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

    #[test]
    fn prunes_users_no_longer_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::dev(dir.path());
        let id =
            |s: &str| UserId::parse(&if cfg!(windows) { format!("S-1-5-21-1-2-3-{s}") } else { s.into() }).unwrap();
        let (kept, denied) = (id("1000"), id("1001"));
        // 名单还不存在、目录也不存在
        prune(&layout).unwrap();
        for user in [&kept, &denied] {
            prepare(&layout, user).unwrap();
            #[cfg(unix)]
            fsutil::create_subdirs(&layout.run, &Path::new("owners").join(user.as_str()), 0o700).unwrap();
        }
        fs::create_dir(layout.state.join("owners/other")).unwrap();
        let mut users = AllowedUsers::default();
        users.allow(kept.clone());
        users.save(&layout.allowed_users()).unwrap();

        prune(&layout).unwrap();
        assert!(layout.owner_home(&kept).is_dir());
        assert!(!layout.owner_home(&denied).exists());
        assert!(layout.state.join("owners/other").is_dir());
        #[cfg(unix)]
        assert_eq!((layout.owner_run(&kept).is_dir(), layout.owner_run(&denied).exists()), (true, false));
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
