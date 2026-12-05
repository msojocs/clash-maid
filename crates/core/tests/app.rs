//! 用真实的 mihomo 测试 AppCore：启动恢复、代理选择、模式切换、启停和退出。
//! 设置 `CG_TEST_MIHOMO=<mihomo 路径>` 时运行，否则跳过。
//!
//! 关闭了所有入站端口，也不开 TUN，不会影响本机网络。

#![cfg(unix)]

use std::time::Duration;

use cg_config::{AppPaths, ConfigStore, ProfileItem, ProfileKind, Profiles};
use cg_core::core::manager::CoreState;
use cg_core::{AppCore, Bundled};
use cg_mihomo::TunnelMode;
use tokio::runtime::Handle;

const PROFILE: &str = "mode: rule\nproxies: []\n\
                       proxy-groups: [{name: Select, type: select, proxies: [DIRECT, REJECT]}]\n\
                       rules: ['MATCH,Select']\n";

async fn within<T>(what: &str, fut: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(30), fut).await {
        Ok(value) => value,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

fn is_running(app: &AppCore) -> bool {
    matches!(app.run_state().borrow().core, CoreState::Running { .. })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_with_real_core() {
    let Some(binary) = std::env::var_os("CG_TEST_MIHOMO") else {
        eprintln!("CG_TEST_MIHOMO is not set, skipped");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::at(tmp.path().join("data"));
    paths.ensure().unwrap();
    // 有了 geo 数据，启动内核前不去下载；规则用不到，内容无所谓
    for name in ["Country.mmdb", "ASN.mmdb", "GeoIP.dat", "GeoSite.dat"] {
        std::fs::write(paths.mihomo_home().join(name), b"").unwrap();
    }
    let install = tmp.path().join("install");
    std::fs::create_dir_all(install.join("cores")).unwrap();
    std::os::unix::fs::symlink(binary, install.join("cores").join("maid-mihomo")).unwrap();
    std::fs::write(paths.settings_file(), "core:\n  ports:\n    mixed: false\n").unwrap();

    let (store, _) = ConfigStore::<Profiles>::load(paths.profiles_file());
    let mut profiles = Profiles::clone(&store.get());
    let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "Demo"));
    for item in &added {
        std::fs::write(paths.profile_file(&item.file), item.kind.template()).unwrap();
    }
    std::fs::write(paths.profile_file(&added[0].file), PROFILE).unwrap();
    let uid = added[0].uid.clone();
    profiles.current = Some(uid.clone());
    store.update(|p| *p = profiles).await.unwrap();
    drop(store);

    let mut bundled = Bundled::in_install_dir(&install);
    bundled.use_system_service = false;
    let (app, report) = AppCore::start(paths.clone(), bundled, &Handle::current()).await.unwrap();
    assert!(!report.first_run);
    assert!(report.loads.is_empty(), "{:?}", report.loads);

    // 第一次启动：内核随应用启动
    within("boot", app.boot()).await.unwrap();
    assert!(is_running(&app), "{:?}", app.run_state().borrow().core);
    assert_eq!(app.runtime_config().borrow().as_ref().unwrap().profile_uid.as_ref(), Some(&uid));

    within("proxies", app.proxies().refresh()).await.unwrap();
    assert_eq!(app.proxies().view().group("Select").unwrap().group.now.as_deref(), Some("DIRECT"));
    within("select", app.proxies().select("Select", "REJECT")).await.unwrap();
    assert_eq!(app.proxies().view().group("Select").unwrap().group.now.as_deref(), Some("REJECT"));

    let version = within("version", app.call(|c| async move { c.version().await })).await.unwrap();
    assert!(!version.version.is_empty());

    within("mode", app.set_mode(TunnelMode::Global)).await.unwrap();
    assert_eq!(app.runtime_config().borrow().as_ref().unwrap().mode(), "global");
    within("proxies", app.proxies().refresh()).await.unwrap();
    assert_eq!(app.proxies().view().mode, TunnelMode::Global);

    within("stop", app.stop_core()).await.unwrap();
    assert!(!app.app_state().borrow().running);
    assert!(matches!(app.run_state().borrow().core, CoreState::Stopped));
    within("start", app.start_core()).await.unwrap();
    assert!(app.app_state().borrow().running);
    assert!(is_running(&app));

    app.on_wake();
    within("proxies", app.proxies().refresh()).await.unwrap();

    // 退出：选择写入订阅，内核停止，下次启动时仍然启动内核
    within("shutdown", app.shutdown()).await.unwrap();
    assert!(matches!(app.run_state().borrow().core, CoreState::Stopped));
    assert!(app.app_state().borrow().running);
    let saved = ConfigStore::<Profiles>::load(paths.profiles_file()).0.get();
    let selected = &saved.find(&uid).unwrap().selected;
    assert!(selected.iter().any(|s| s.name == "Select" && s.now == "REJECT"), "{selected:?}");
}
