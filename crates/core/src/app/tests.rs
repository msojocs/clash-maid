use cg_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT};
use cg_config::{ProfileItem, ProfileKind, Uid};
use tempfile::TempDir;

use super::*;
use crate::runtime::service::tests::drain;

fn data_dir() -> (TempDir, AppPaths) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::at(tmp.path().join("data"));
    (tmp, paths)
}

/// 没有内置内核
async fn start(paths: &AppPaths) -> (AppCore, StartupReport) {
    AppCore::start(paths.clone(), Bundled::default(), &Handle::current()).await.unwrap()
}

/// 加入一个本地订阅（含配套增强项）并设为当前订阅
async fn add_current_profile(paths: &AppPaths, text: &str) -> Uid {
    paths.ensure().unwrap();
    let (store, _) = ConfigStore::<Profiles>::load(paths.profiles_file());
    let mut profiles = Profiles::clone(&store.get());
    let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "Demo"));
    for item in &added {
        std::fs::write(paths.profile_file(&item.file), item.kind.template()).unwrap();
    }
    std::fs::write(paths.profile_file(&added[0].file), text).unwrap();
    let uid = added[0].uid.clone();
    profiles.current = Some(uid.clone());
    store.update(|p| *p = profiles).await.unwrap();
    uid
}

fn is_stopped(app: &AppCore) -> bool {
    matches!(app.run_state().borrow().core, CoreState::Stopped)
}

#[tokio::test]
async fn first_start_prepares_the_data_dir() {
    let (_tmp, paths) = data_dir();
    let (app, report) = start(&paths).await;
    assert!(report.first_run);
    assert!(report.loads.is_empty(), "{:?}", report.loads);
    let profiles = app.profiles().get();
    for uid in [GLOBAL_MERGE, GLOBAL_SCRIPT] {
        let item = profiles.find(uid).unwrap();
        assert_eq!(std::fs::read_to_string(paths.profile_file(&item.file)).unwrap(), item.kind.template());
    }
    assert!(app.runtime_config().borrow().is_none());
    assert!(is_stopped(&app));
    drop(app);

    // 订阅列表丢了：重新加入全局增强项，已有的文件不被模板覆盖
    let merge = paths.profile_file(&profiles.find(GLOBAL_MERGE).unwrap().file);
    std::fs::write(&merge, "mode: global\n").unwrap();
    std::fs::remove_file(paths.profiles_file()).unwrap();
    let (app, report) = start(&paths).await;
    assert!(!report.first_run);
    assert!(app.profiles().get().find(GLOBAL_MERGE).is_some());
    assert_eq!(std::fs::read_to_string(&merge).unwrap(), "mode: global\n");
}

#[tokio::test]
async fn damaged_files_are_reported() {
    let (_tmp, paths) = data_dir();
    paths.ensure().unwrap();
    std::fs::write(paths.settings_file(), "core: [\n").unwrap();
    let (_app, report) = start(&paths).await;
    assert!(!report.first_run);
    let [(path, load)] = report.loads.as_slice() else { panic!("{:?}", report.loads) };
    assert_eq!(*path, paths.settings_file());
    assert_eq!(load.source, LoadSource::Default);
    assert_eq!(load.broken.len(), 1);
}

#[tokio::test]
async fn boot_without_a_core() {
    let (_tmp, paths) = data_dir();
    let (app, _) = start(&paths).await;
    assert_eq!(app.boot().await.unwrap_err().kind, ErrorKind::CoreNotFound);
    assert!(matches!(app.run_state().borrow().core, CoreState::Failed { .. }));
    assert!(app.runtime_config().borrow().is_some());
    // 只执行一次
    app.boot().await.unwrap();

    let e = app.call(|c| async move { c.version().await }).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::CoreNotRunning);
    app.on_wake();
}

#[tokio::test]
async fn broken_profile_falls_back() {
    let (_tmp, paths) = data_dir();
    let uid = add_current_profile(&paths, "proxies: [\n").await;
    std::fs::write(paths.state_file(), "running: false\n").unwrap();
    let (app, _) = start(&paths).await;
    let mut events = app.events();
    app.boot().await.unwrap();

    let notices: Vec<Notice> = drain(&mut events)
        .into_iter()
        .filter_map(|e| match e {
            CoreEvent::Notice(n) => Some(n),
            _ => None,
        })
        .collect();
    let [notice] = notices.as_slice() else { panic!("{notices:?}") };
    assert_eq!((notice.level, notice.key), (NoticeLevel::Warning, "notice.profile_fallback"));
    assert_eq!(app.runtime_config().borrow().as_ref().unwrap().profile_uid, None);
    // 订阅列表不变，修好之后还能用
    assert_eq!(app.profiles().get().current.as_ref(), Some(&uid));
    assert!(is_stopped(&app));
}

#[tokio::test]
async fn running_flag_is_remembered() {
    let (_tmp, paths) = data_dir();
    paths.ensure().unwrap();
    std::fs::write(paths.state_file(), "running: false\n").unwrap();
    let (app, _) = start(&paths).await;
    app.boot().await.unwrap();
    assert!(is_stopped(&app));

    assert_eq!(app.start_core().await.unwrap_err().kind, ErrorKind::CoreNotFound);
    assert!(app.app_state().borrow().running);
    app.stop_core().await.unwrap();
    assert!(!app.app_state().borrow().running);
    assert!(is_stopped(&app));
    let (saved, _) = ConfigStore::<AppState>::load(paths.state_file());
    assert!(!saved.get().running);

    // 内核停止时只记录配置
    app.set_mode(TunnelMode::Global).await.unwrap();
    assert_eq!(app.runtime_config().borrow().as_ref().unwrap().mode(), "global");
    app.shutdown().await.unwrap();
}
