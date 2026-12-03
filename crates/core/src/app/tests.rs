use cg_config::cvr;
use cg_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT};
use cg_config::settings::Theme;
use cg_config::{ProfileItem, ProfileKind, Uid};
use tempfile::TempDir;

use super::*;
use crate::runtime::service::tests::drain;

fn data_dir() -> (TempDir, AppPaths) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::at(tmp.path().join("data"));
    (tmp, paths)
}

/// 没有内置内核。先放好 geo 数据，启动内核前不去下载
async fn start(paths: &AppPaths) -> (AppCore, StartupReport) {
    paths.ensure().unwrap();
    for file in crate::geo::GEO_FILES {
        std::fs::write(paths.mihomo_home().join(file.name), b"").unwrap();
    }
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

/// 目录下所有文件的内容（含子目录）
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    files.sort();
    files
}

#[tokio::test]
async fn imports_from_clash_verge_rev() {
    let (tmp, paths) = data_dir();
    let cvr = tmp.path().join("cvr");
    std::fs::create_dir_all(cvr.join("profiles")).unwrap();
    std::fs::create_dir_all(cvr.join("icons")).unwrap();
    std::fs::write(
        cvr.join("verge.yaml"),
        "theme_mode: dark\ntheme_setting: { success_color: '#15803d' }\nhotkeys:\n  - clash_mode_rule,CmdOrCtrl+Alt+R\n",
    )
    .unwrap();
    std::fs::write(cvr.join("config.yaml"), "mode: global\nallow-lan: true\n").unwrap();
    std::fs::write(
        cvr.join("profiles.yaml"),
        "current: Lsample00001\nitems:\n  - { uid: Lsample00001, type: local, name: Sample, file: Lsample00001.yaml }\n",
    )
    .unwrap();
    std::fs::write(cvr.join("profiles/Lsample00001.yaml"), "proxies: []\n").unwrap();
    std::fs::write(cvr.join("icons/common.png"), b"png").unwrap();
    let before = snapshot(&cvr);

    let ours = add_current_profile(&paths, "proxies: []\n").await;
    std::fs::write(paths.state_file(), "running: false\n").unwrap();
    let (app, _) = start(&paths).await;
    app.boot().await.unwrap();

    let hotkey: HotkeyNormalizer = Arc::new(|k: &str| Some(k.to_ascii_lowercase().replace("cmdorctrl", "ctrl")));
    let report = app.import_cvr(cvr.clone(), hotkey).await.unwrap();
    assert_eq!(report.profiles, ["Sample"]);
    assert!(report.base);
    let backup = report
        .notes
        .iter()
        .find_map(|n| match n {
            cvr::Note::BackedUp(dir) => Some(dir.clone()),
            _ => None,
        })
        .unwrap();
    assert!(backup.starts_with(paths.backups_dir()));
    assert!(backup.join("profiles.yaml").is_file());
    let failed: Vec<_> = report.notes.iter().filter(|n| matches!(n, cvr::Note::Failed { .. })).collect();
    assert!(failed.is_empty(), "{failed:?}");

    let profiles = app.profiles().get();
    assert!(profiles.find(&ours).is_some(), "our profiles are kept");
    assert_eq!(profiles.current.as_deref(), Some("Lsample00001"));
    let item = profiles.find("Lsample00001").unwrap();
    assert_eq!(std::fs::read_to_string(paths.profile_file(&item.file)).unwrap(), "proxies: []\n");
    let runtime = app.runtime_config().borrow().clone().unwrap();
    assert_eq!(runtime.profile_uid.as_deref(), Some("Lsample00001"));
    assert_eq!(runtime.mode(), "global");

    let settings = app.settings().borrow().clone();
    assert_eq!(settings.general.theme, Theme::Dark);
    let theme = std::fs::read_to_string(paths.themes_dir().join(cvr::THEME_FILE)).unwrap();
    assert!(theme.contains("#15803D"));
    let dark_theme = settings.general.dark_theme.clone().unwrap();
    assert!(theme.contains(&dark_theme));
    assert_eq!(app.base().borrow().mode(), "global");
    assert_eq!(std::fs::read(paths.icons_dir().join("common.png")).unwrap(), b"png");
    assert_eq!(snapshot(&cvr), before, "the CVR directory is never modified");

    // 再导入一次：同 uid 的订阅被替换，已有的图标不覆盖
    std::fs::write(paths.icons_dir().join("common.png"), b"mine").unwrap();
    let hotkey: HotkeyNormalizer = Arc::new(|_| None);
    let report = app.import_cvr(cvr.clone(), hotkey).await.unwrap();
    assert_eq!(report.replaced, ["Sample"]);
    let backup = report.notes.iter().find_map(|n| match n {
        cvr::Note::BackedUp(dir) => Some(dir.clone()),
        _ => None,
    });
    assert_eq!(std::fs::read_to_string(backup.unwrap().join(cvr::THEME_FILE)).unwrap(), theme);
    assert_eq!(std::fs::read(paths.icons_dir().join("common.png")).unwrap(), b"mine");
    assert_eq!(app.profiles().get().items.len(), profiles.items.len());

    // 不像 CVR 的目录：什么也不改
    let err = app.import_cvr(tmp.path().join("missing"), Arc::new(|_| None)).await.unwrap_err();
    assert!(!err.to_string().is_empty());
}
