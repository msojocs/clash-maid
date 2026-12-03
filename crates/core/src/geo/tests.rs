use std::sync::Arc;

use parking_lot::Mutex as SyncMutex;

use super::*;
use crate::profiles::download::tests::{response, serve};

fn mmdb(body: &str) -> Vec<u8> {
    let mut data = vec![0; 16];
    data.extend_from_slice(MMDB_MARKER);
    data.extend_from_slice(body.as_bytes());
    data
}

fn dat(body: &str) -> Vec<u8> {
    let mut data = vec![0x0A, body.len() as u8];
    data.extend_from_slice(body.as_bytes());
    data
}

/// meta-rules-dat 发布中的文件
fn release(tag: &str) -> Vec<(&'static str, Vec<u8>)> {
    GEO_FILES
        .iter()
        .map(|f| {
            let data = match f.format {
                Format::Mmdb => mmdb(&format!("{tag}-{}", f.upstream)),
                Format::Dat => dat(&format!("{tag}-{}", f.upstream)),
            };
            (f.upstream, data)
        })
        .collect()
}

/// `/<文件>` 和 `/<文件>.sha256sum`，`sums` 为假时 sha256sum 列的是另一份内容
async fn mirror(files: Vec<(&'static str, Vec<u8>)>, sums: bool) -> (String, Arc<SyncMutex<Vec<String>>>) {
    let (addr, seen) = serve(move |head| {
        for (name, data) in &files {
            if head.starts_with(&format!("GET /{name}.sha256sum ")) {
                let sha256 = if sums { hex::encode(Sha256::digest(data)) } else { "0".repeat(64) };
                return response("200 OK", &[], format!("{sha256}  {name}\n").as_bytes());
            }
            if head.starts_with(&format!("GET /{name} ")) {
                return response("200 OK", &[], data);
            }
        }
        response("404 Not Found", &[], b"")
    })
    .await;
    (format!("http://{addr}"), seen)
}

#[test]
fn sha256sum_lines() {
    let sha = "ab".repeat(32);
    assert_eq!(parse_sha256sum(&format!("{sha}  geoip.dat\n"), "geoip.dat"), Some(sha.clone()));
    assert_eq!(parse_sha256sum(&format!("{sha} *geoip.dat\r\n"), "geoip.dat"), Some(sha.clone()));
    assert_eq!(parse_sha256sum(&format!("{sha}  geosite.dat\n"), "geoip.dat"), None);
    assert_eq!(parse_sha256sum("abc  geoip.dat\n", "geoip.dat"), None);
}

#[tokio::test]
async fn downloads_missing_files_and_falls_back_to_the_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("mihomo");
    fs::create_dir(&home).unwrap();
    // 已有的文件名大小写不同
    fs::write(home.join("geosite.DAT"), dat("old")).unwrap();

    // Windows 上文件名不区分大小写，要看目录里实际的名字
    let has_standard_geosite = || fs::read_dir(&home).unwrap().any(|e| e.unwrap().file_name() == "GeoSite.dat");

    let (broken, broken_seen) = mirror(Vec::new(), true).await;
    let (good, _) = mirror(release("v1"), true).await;
    let geo = GeoData::new(home.clone()).with_sources([broken, good]);
    let progress = geo.subscribe();

    assert_eq!(geo.ensure().await.unwrap(), 3);
    assert_eq!(fs::read(home.join("Country.mmdb")).unwrap(), mmdb("v1-geoip.metadb"));
    assert_eq!(fs::read(home.join("ASN.mmdb")).unwrap(), mmdb("v1-GeoLite2-ASN.mmdb"));
    assert_eq!(fs::read(home.join("GeoIP.dat")).unwrap(), dat("v1-geoip.dat"));
    assert_eq!(fs::read(home.join("geosite.DAT")).unwrap(), dat("old"));
    assert!(!has_standard_geosite());
    assert_eq!(*progress.borrow(), GeoProgress::Idle);
    // 第一个来源失败后，之后的文件先试镜像
    let seen = broken_seen.lock().clone();
    assert!(!seen.is_empty() && seen.iter().all(|h| h.starts_with("GET /geoip.metadb.sha256sum ")), "{seen:?}");

    // 都有了
    assert_eq!(geo.ensure().await.unwrap(), 0);
    // 全部更新时写回原来的文件
    assert_eq!(geo.download(Scope::All, &CancellationToken::new()).await.unwrap(), 4);
    assert_eq!(fs::read(home.join("geosite.DAT")).unwrap(), dat("v1-geosite.dat"));
    assert!(!has_standard_geosite());

    let status = geo.status().await.unwrap();
    assert_eq!(status.len(), 4);
    assert!(status.iter().all(|s| s.present.is_some()));
    assert_eq!(status[3].path, home.join("geosite.DAT"));
}

#[tokio::test]
async fn rejects_mismatched_and_malformed_files() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("mihomo");
    let (wrong_sum, _) = mirror(release("v1"), false).await;
    let geo = GeoData::new(home.clone()).with_sources([wrong_sum]);
    let e = geo.ensure().await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::GeoData);
    assert!(e.detail.contains("Country.mmdb: the sha256 of geoip.metadb does not match"), "{e}");
    assert!(e.detail.contains("GeoSite.dat"), "{e}");
    assert!(geo.status().await.unwrap().iter().all(|s| s.present.is_none()));

    // sha256 对得上，内容却是别的格式；其他文件照常写入
    let mut files = release("v2");
    files[0].1 = dat("not-mmdb");
    let (swapped, _) = mirror(files, true).await;
    let geo = GeoData::new(home.clone()).with_sources([swapped]);
    let e = geo.ensure().await.unwrap_err();
    assert!(e.detail.contains("Country.mmdb must be a MaxMind database"), "{e}");
    let present: Vec<_> =
        geo.status().await.unwrap().into_iter().filter(|s| s.present.is_some()).map(|s| s.file.name).collect();
    assert_eq!(present, ["ASN.mmdb", "GeoIP.dat", "GeoSite.dat"]);
}

#[tokio::test]
async fn download_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let (source, _) = mirror(release("v1"), true).await;
    let geo = GeoData::new(dir.path().to_owned()).with_sources([source]);
    let token = CancellationToken::new();
    token.cancel();
    let e = geo.download(Scope::All, &token).await.unwrap_err();
    assert!(e.is_cancelled());
    assert!(geo.status().await.unwrap().iter().all(|s| s.present.is_none()));
}

#[tokio::test]
async fn imports_known_files() {
    let dir = tempfile::tempdir().unwrap();
    let (picked, home) = (dir.path().join("picked"), dir.path().join("mihomo"));
    fs::create_dir(&picked).unwrap();
    fs::write(picked.join("GeoLite2-ASN.mmdb"), mmdb("asn")).unwrap();
    fs::write(picked.join("geoip.dat"), dat("ip")).unwrap();
    fs::write(picked.join("geosite.dat"), b"<html>").unwrap();
    fs::write(picked.join("Country.MMDB"), mmdb("country")).unwrap();
    fs::write(picked.join("geoip.metadb"), mmdb("meta")).unwrap();
    fs::write(picked.join("rules.yaml"), b"x").unwrap();
    let geo = GeoData::new(home.clone());
    let import = |names: &[&str]| geo.import(names.iter().map(|n| picked.join(n)).collect());

    assert_eq!(import(&["GeoLite2-ASN.mmdb", "geoip.dat"]).await.unwrap(), ["ASN.mmdb", "GeoIP.dat"]);
    assert_eq!(fs::read(home.join("ASN.mmdb")).unwrap(), mmdb("asn"));
    assert_eq!(fs::read(home.join("GeoIP.dat")).unwrap(), dat("ip"));

    // 有一个不对时什么都不写
    let e = import(&["Country.MMDB", "geosite.dat"]).await.unwrap_err();
    assert!(e.detail.contains("GeoSite.dat must be a v2ray geo list"), "{e}");
    assert!(!home.join("Country.mmdb").exists());
    let e = import(&["rules.yaml"]).await.unwrap_err();
    assert!(e.detail.contains("rules.yaml is not a geo data file"), "{e}");
    let e = import(&["Country.MMDB", "geoip.metadb"]).await.unwrap_err();
    assert!(e.detail.contains("more than one file for Country.mmdb"), "{e}");

    assert_eq!(import(&["geoip.metadb"]).await.unwrap(), ["Country.mmdb"]);
    assert_eq!(fs::read(home.join("Country.mmdb")).unwrap(), mmdb("meta"));
}
