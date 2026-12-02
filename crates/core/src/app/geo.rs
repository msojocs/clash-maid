//! 内置 geo 数据（docs/02-core.md §4）：首次启动时还没有下载过，从安装目录复制到内核工作目录。

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cg_config::fs::with_suffix;

/// mihomo 按不区分大小写的方式查找这些文件
pub const GEO_FILES: [&str; 4] = ["Country.mmdb", "ASN.mmdb", "GeoIP.dat", "GeoSite.dat"];

/// 目标不存在或者比内置的旧时复制，复制后的修改时间与内置的相同。
/// 内核自动更新过的文件比内置的新，不会被覆盖。返回复制的文件数。
pub fn seed_geo_data(resources: &Path, home: &Path) -> io::Result<usize> {
    let mut copied = 0;
    for name in GEO_FILES {
        let source = resources.join(name);
        let meta = match fs::metadata(&source) {
            Ok(meta) if meta.is_file() => meta,
            _ => continue,
        };
        let modified = meta.modified()?;
        let target = find_ignore_case(home, name)?.unwrap_or_else(|| home.join(name));
        let current = fs::metadata(&target).and_then(|m| m.modified()).ok();
        if current.is_some_and(|t| t >= modified) {
            continue;
        }
        copy_with_mtime(&source, &target, modified)?;
        copied += 1;
    }
    Ok(copied)
}

fn find_ignore_case(dir: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// 先复制到临时文件再改名，内核不会读到一半的文件
fn copy_with_mtime(source: &Path, target: &Path, modified: SystemTime) -> io::Result<()> {
    let temp = with_suffix(target, ".seeding");
    let result = fs::copy(source, &temp)
        .and_then(|_| File::options().write(true).open(&temp)?.set_modified(modified))
        .and_then(|()| fs::rename(&temp, target));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn set_mtime(path: &Path, at: SystemTime) {
        File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
    }

    fn mtime(path: &Path) -> SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn copies_missing_and_outdated_files() {
        let dir = tempfile::tempdir().unwrap();
        let (resources, home) = (dir.path().join("resources"), dir.path().join("home"));
        fs::create_dir_all(&resources).unwrap();
        fs::create_dir_all(&home).unwrap();
        let built = SystemTime::now() - Duration::from_secs(3600);
        for name in ["Country.mmdb", "GeoIP.dat", "GeoSite.dat"] {
            fs::write(resources.join(name), format!("bundled {name}")).unwrap();
            set_mtime(&resources.join(name), built);
        }
        // 内核自己下载的文件，名字大小写不同
        fs::write(home.join("geosite.dat"), "downloaded").unwrap();

        assert_eq!(seed_geo_data(&resources, &home).unwrap(), 2);
        assert_eq!(fs::read_to_string(home.join("GeoIP.dat")).unwrap(), "bundled GeoIP.dat");
        assert_eq!(mtime(&home.join("GeoIP.dat")), built);
        assert_eq!(fs::read_to_string(home.join("geosite.dat")).unwrap(), "downloaded");
        assert!(!home.join("ASN.mmdb").exists());
        assert_eq!(seed_geo_data(&resources, &home).unwrap(), 0);

        // 新版本的安装包带来更新的数据；大小写不同的旧文件原地替换
        let newer = SystemTime::now();
        fs::write(resources.join("GeoSite.dat"), "bundled v2").unwrap();
        set_mtime(&resources.join("GeoSite.dat"), newer);
        assert_eq!(seed_geo_data(&resources, &home).unwrap(), 1);
        assert_eq!(fs::read_to_string(home.join("geosite.dat")).unwrap(), "bundled v2");
        let names: Vec<_> = fs::read_dir(&home).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 3, "{names:?}");

        // 没有安装目录时什么都不做
        assert_eq!(seed_geo_data(&dir.path().join("missing"), &home).unwrap(), 0);
    }
}
