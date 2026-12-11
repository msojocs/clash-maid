use std::io::Write as _;

use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};

use super::*;

fn gz(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// 按 APPNOTE 拼一个最简单的 zip：(文件名, 内容, 是否压缩)，结尾带一段注释
fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    fn put(out: &mut Vec<u8>, fields: &[(u32, usize)]) {
        for &(value, len) in fields {
            out.extend_from_slice(&value.to_le_bytes()[..len]);
        }
    }
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for &(name, data, deflate) in entries {
        let body = if deflate {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap()
        } else {
            data.to_vec()
        };
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let method = if deflate { 8 } else { 0 };
        let (packed, size, name_len) = (body.len() as u32, data.len() as u32, name.len() as u32);
        let offset = out.len() as u32;
        // 本地文件头：签名、版本、标志、方法、时间、日期、CRC、压缩后、原始大小、文件名长度、扩展字段长度
        put(
            &mut out,
            &[
                (LOCAL_HEADER, 4),
                (20, 2),
                (0, 2),
                (method, 2),
                (0, 4),
                (crc.sum(), 4),
                (packed, 4),
                (size, 4),
                (name_len, 2),
                (0, 2),
            ],
        );
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&body);
        // 中央目录：多了创建版本、注释长度、磁盘号、内外部属性和本地头的位置
        put(
            &mut central,
            &[
                (CENTRAL_HEADER, 4),
                (20, 2),
                (20, 2),
                (0, 2),
                (method, 2),
                (0, 4),
                (crc.sum(), 4),
                (packed, 4),
                (size, 4),
                (name_len, 2),
                (0, 2),
                (0, 2),
                (0, 2),
                (0, 2),
                (0, 4),
                (offset, 4),
            ],
        );
        central.extend_from_slice(name.as_bytes());
    }
    let comment = b"made by the tests";
    let (central_at, central_len, count) = (out.len() as u32, central.len() as u32, entries.len() as u32);
    out.extend_from_slice(&central);
    out.extend_from_slice(&EOCD);
    put(
        &mut out,
        &[(0, 2), (0, 2), (count, 2), (count, 2), (central_len, 4), (central_at, 4), (comment.len() as u32, 2)],
    );
    out.extend_from_slice(comment);
    out
}

#[test]
fn asset_names() {
    let p = package(RELEASES, CoreChannel::Stable, "v1.19.34", "linux", "x86_64", "v3").unwrap();
    assert_eq!(p.name, "mihomo-linux-amd64-v3-v1.19.34.gz");
    assert_eq!(p.url, format!("{RELEASES}/download/v1.19.34/mihomo-linux-amd64-v3-v1.19.34.gz"));
    assert_eq!(p.format, PackageFormat::Gz);

    let p = package(RELEASES, CoreChannel::Alpha, "alpha-faf5a5e", "windows", "x86_64", "compatible").unwrap();
    assert_eq!(
        p.url,
        format!("{RELEASES}/download/Prerelease-Alpha/mihomo-windows-amd64-compatible-alpha-faf5a5e.zip")
    );
    assert_eq!(p.format, PackageFormat::Zip);

    // arm64 没有变体
    let p = package(RELEASES, CoreChannel::Stable, "v1.19.34", "linux", "aarch64", "v3").unwrap();
    assert_eq!(p.name, "mihomo-linux-arm64-v1.19.34.gz");

    let p = package(RELEASES, CoreChannel::Stable, "v1.19.34", "macos", "aarch64", "v3").unwrap();
    assert_eq!(p.name, "mihomo-darwin-arm64-v1.19.34.gz");
    assert_eq!(p.format, PackageFormat::Gz);

    let p = package(RELEASES, CoreChannel::Stable, "v1.19.34", "macos", "x86_64", "v2").unwrap();
    assert_eq!(p.name, "mihomo-darwin-amd64-v2-v1.19.34.gz");

    for (os, arch) in [("freebsd", "aarch64"), ("linux", "riscv64")] {
        let e = package(RELEASES, CoreChannel::Stable, "v1.19.34", os, arch, "v1").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
    }
    assert_eq!(version_url(RELEASES, CoreChannel::Stable), format!("{RELEASES}/latest/download/version.txt"));
    assert_eq!(version_url(RELEASES, CoreChannel::Alpha), format!("{RELEASES}/download/Prerelease-Alpha/version.txt"));
    assert!(["v1", "v2", "v3"].contains(&amd64_level()));
}

#[test]
fn versions() {
    assert_eq!(release_version("v1.19.34\n").as_deref(), Some("v1.19.34"));
    assert_eq!(release_version(" alpha-faf5a5e ").as_deref(), Some("alpha-faf5a5e"));
    for bad in ["", "<html>", "v1/../x", &"a".repeat(65)] {
        assert_eq!(release_version(bad), None, "{bad}");
    }

    let available = |current: Option<&str>, latest: &str| {
        CoreUpdate { channel: CoreChannel::Stable, current: current.map(Into::into), latest: latest.into() }.available()
    };
    assert!(available(None, "v1.19.34"));
    // 按数字比较，不是按字符串
    assert!(available(Some("v1.19.9"), "v1.19.34"));
    assert!(!available(Some("v1.19.34"), "v1.19.34"));
    assert!(!available(Some("v1.20.0"), "v1.19.34"));
    assert!(available(Some("alpha-1a2b3c4"), "alpha-faf5a5e"));
    assert!(!available(Some("alpha-faf5a5e"), "alpha-faf5a5e"));
}

#[test]
fn extracts_packages() {
    let core = b"fake core ".repeat(1000);
    assert_eq!(extract(&gz(&core), PackageFormat::Gz).unwrap(), core);
    let mut broken = gz(&core);
    let crc_at = broken.len() - 8;
    broken[crc_at] ^= 0xff;
    assert_eq!(extract(&broken, PackageFormat::Gz).unwrap_err().kind, ErrorKind::CoreUpgrade);
    assert!(extract(b"not gzip", PackageFormat::Gz).is_err());
    assert!(extract(&gz(b""), PackageFormat::Gz).is_err());

    let package = zip(&[("README.md", b"hello", false), ("bin/", b"", false), ("bin/mihomo-windows.EXE", &core, true)]);
    assert_eq!(extract(&package, PackageFormat::Zip).unwrap(), core);
    let stored = zip(&[("mihomo.exe", &core, false)]);
    assert_eq!(extract(&stored, PackageFormat::Zip).unwrap(), core);

    // 本地头 30 字节加文件名之后就是数据
    let mut broken = stored.clone();
    broken[30 + "mihomo.exe".len()] ^= 0xff;
    assert!(extract(&broken, PackageFormat::Zip).unwrap_err().detail.contains("checksum"));
    let e = extract(&zip(&[("README.md", b"hello", true)]), PackageFormat::Zip).unwrap_err();
    assert!(e.detail.contains("executable"), "{e}");
    assert!(extract(b"PK", PackageFormat::Zip).is_err());
    assert!(extract(&stored[..stored.len() / 2], PackageFormat::Zip).is_err());
}

#[test]
fn swaps_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("stable/mihomo");
    let staged = dir.path().join("staged");
    let read = |path: &Path| fs::read_to_string(path).unwrap();

    // 还没有用户副本：回滚就是删掉新内核
    fs::write(&staged, "v1").unwrap();
    assert_eq!(swap(&staged, &target).unwrap(), None);
    assert_eq!(read(&target), "v1");
    assert!(!staged.exists());
    restore(&target, None).unwrap();
    assert!(!target.exists());

    fs::write(&target, "v1").unwrap();
    fs::write(&staged, "v2").unwrap();
    let backup = swap(&staged, &target).unwrap().unwrap();
    assert_eq!(backup.file_name().unwrap(), "mihomo.old");
    assert_eq!((read(&target), read(&backup)), ("v2".into(), "v1".into()));
    // 上次的备份被替换
    fs::write(&staged, "v3").unwrap();
    let backup = swap(&staged, &target).unwrap().unwrap();
    assert_eq!((read(&target), read(&backup)), ("v3".into(), "v2".into()));
    restore(&target, Some(&backup)).unwrap();
    assert_eq!(read(&target), "v2");
    assert!(!backup.exists());

    // 暂存的文件不见了：旧副本放回原处
    assert!(swap(&staged, &target).is_err());
    assert_eq!(read(&target), "v2");
}

#[cfg(windows)]
#[test]
fn retries_transient_sharing_violations() {
    let mut attempts = 0;
    let mut slept = Vec::new();
    let value = retry_busy_with(
        &[10, 20, 40],
        |d| slept.push(d.as_millis()),
        || {
            attempts += 1;
            if attempts < 3 { Err(io::Error::from_raw_os_error(32)) } else { Ok("done") }
        },
    )
    .unwrap();
    assert_eq!(value, "done");
    assert_eq!(slept, [10, 20]);

    // 非占用错误不重试
    let mut slept = Vec::new();
    let err = retry_busy_with(
        &[10, 20],
        |d| slept.push(d.as_millis()),
        || Err::<(), _>(io::Error::new(io::ErrorKind::NotFound, "missing")),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(slept.is_empty());

    // 重试耗尽后返回最后一次错误
    let mut slept = Vec::new();
    let err =
        retry_busy_with(&[10, 20], |d| slept.push(d.as_millis()), || Err::<(), _>(io::Error::from_raw_os_error(32)))
            .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(32));
    assert_eq!(slept, [10, 20]);
}

#[cfg(unix)]
#[tokio::test]
async fn installs_from_the_release_page() {
    use parking_lot::Mutex;

    use crate::profiles::download::tests::{response, serve};
    use crate::runtime::service::tests::setup;

    let fake_core = |version: &str| gz(format!("#!/bin/sh\necho 'Mihomo Meta {version} linux'\n").as_bytes());
    // version.txt 的内容和发行包
    let release = Arc::new(Mutex::new(("v9.9.9\n".to_owned(), fake_core("v9.9.9"))));
    let served = release.clone();
    let (addr, seen) = serve(move |head| {
        let release = served.lock();
        if head.contains("/version.txt ") {
            response("200 OK", &[], release.0.as_bytes())
        } else if head.contains(".gz ") {
            response("200 OK", &[], &release.1)
        } else {
            response("404 Not Found", &[], b"")
        }
    })
    .await;

    let f = setup();
    f.settings.update(|s| s.core.core_variant = Some("compatible".into())).await.unwrap();
    let locator = Arc::new(CoreLocator::new(f.paths.cores_dir(), Vec::new()));
    let mut upgrader = CoreUpgrader::new(UpgraderDeps {
        cores_dir: f.paths.cores_dir(),
        locator: locator.clone(),
        settings: f.settings.clone(),
        core: f.core.clone(),
        config: f.service.subscribe(),
        service: None,
        service_admin: None,
    });
    upgrader.releases = format!("http://{addr}");
    let progress = upgrader.subscribe();
    let token = CancellationToken::new();

    // 还没有内核
    let update = upgrader.check().await.unwrap();
    assert_eq!(update, CoreUpdate { channel: CoreChannel::Stable, current: None, latest: "v9.9.9".into() });
    assert!(update.available());
    assert_eq!(upgrader.install(&update, &token).await.unwrap(), Upgraded::Done);
    let name = package("", CoreChannel::Stable, "v9.9.9", std::env::consts::OS, std::env::consts::ARCH, "compatible")
        .unwrap()
        .name;
    assert!(seen.lock().iter().any(|head| head.starts_with(&format!("GET /download/v9.9.9/{name} "))));
    let target = locator.user_path(CoreChannel::Stable);
    assert_eq!(query_version(&target).await.unwrap(), "v9.9.9");
    assert!(!f.paths.cores_dir().join(STAGING).exists());
    assert_eq!(*progress.borrow(), UpgradeProgress::Idle);
    // 内核没有运行，升级后也不启动
    assert!(matches!(f.core.state().core, CoreState::Stopped));

    // 下载到的内核与 version.txt 不符：不替换
    release.lock().0 = "v9.9.10".into();
    let update = upgrader.check().await.unwrap();
    assert_eq!((update.current.as_deref(), update.available()), (Some("v9.9.9"), true));
    let e = upgrader.install(&update, &token).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::CoreUpgrade);
    assert!(e.detail.contains("reports v9.9.9 instead of v9.9.10"), "{e}");
    assert_eq!(query_version(&target).await.unwrap(), "v9.9.9");

    release.lock().1 = fake_core("v9.9.10");
    assert_eq!(upgrader.install(&update, &token).await.unwrap(), Upgraded::Done);
    assert_eq!(query_version(&target).await.unwrap(), "v9.9.10");
    assert_eq!(query_version(&with_suffix(&target, ".old")).await.unwrap(), "v9.9.9");

    // 取消和并发
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(upgrader.install(&update, &cancelled).await.unwrap_err().is_cancelled());
    let busy = upgrader.lock().unwrap();
    assert!(upgrader.check().await.unwrap_err().detail.contains("already"));
    drop(busy);
    assert_eq!(*progress.borrow(), UpgradeProgress::Idle);
}

#[cfg(unix)]
#[tokio::test]
async fn falls_back_to_mirror_for_core_upgrade() {
    use crate::profiles::download::tests::{response, serve};
    use crate::runtime::service::tests::setup;

    let fake_core = gz(b"#!/bin/sh\necho 'Mihomo Meta v9.9.11 linux'\n");
    let (primary, primary_seen) = serve(|_| response("502 Bad Gateway", &[], b"")).await;
    let served_core = fake_core.clone();
    let (mirror, mirror_seen) = serve(move |head| {
        if head.contains(&format!("/http://{primary}/latest/download/version.txt ")) {
            response("200 OK", &[], b"v9.9.11\n")
        } else if head.contains(&format!("/http://{primary}/download/v9.9.11/")) && head.contains(".gz ") {
            response("200 OK", &[], &served_core)
        } else {
            response("404 Not Found", &[], b"")
        }
    })
    .await;

    let f = setup();
    f.settings.update(|s| s.core.core_variant = Some("compatible".into())).await.unwrap();
    let locator = Arc::new(CoreLocator::new(f.paths.cores_dir(), Vec::new()));
    let upgrader = CoreUpgrader::new(UpgraderDeps {
        cores_dir: f.paths.cores_dir(),
        locator: locator.clone(),
        settings: f.settings.clone(),
        core: f.core.clone(),
        config: f.service.subscribe(),
        service: None,
        service_admin: None,
    })
    .with_releases(format!("http://{primary}"))
    .with_mirrors([format!("http://{mirror}")]);

    let update = upgrader.check().await.unwrap();
    assert_eq!(update.latest, "v9.9.11");
    let primary_hits_after_check = primary_seen.lock().len();
    assert!(primary_hits_after_check >= 1);

    // install() 直接复用上次成功的镜像，不再请求官方源
    assert_eq!(upgrader.install(&update, &CancellationToken::new()).await.unwrap(), Upgraded::Done);
    assert_eq!(primary_seen.lock().len(), primary_hits_after_check);
    assert!(mirror_seen.lock().len() >= 2);
    let target = locator.user_path(CoreChannel::Stable);
    assert_eq!(query_version(&target).await.unwrap(), "v9.9.11");
}
