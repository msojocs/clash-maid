use std::sync::Arc;

use cm_config::fs::with_suffix;
use cm_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT};
use parking_lot::Mutex;
use serde_yaml_ng::Value;

use super::download::tests::{response, serve};
use super::*;
use crate::runtime::service::tests::{Fixture, drain, setup};

pub(crate) fn service(f: &Fixture) -> ProfileService {
    ProfileService::new(
        &Handle::current(),
        ProfileDeps {
            paths: f.paths.clone(),
            profiles: f.profiles.clone(),
            runtime: f.service.clone(),
            core: f.core.clone(),
            events: f.events_tx.clone(),
        },
    )
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn import_update_switch_delete() {
    let mut f = setup();
    let globals = f.profiles.update(|p| drop(p.ensure_globals())).await.unwrap().new;
    for item in &globals.items {
        std::fs::write(f.paths.profile_file(&item.file), item.kind.template()).unwrap();
    }
    let profiles = service(&f);
    let reply = Arc::new(Mutex::new(response(
        "200 OK",
        &[
            ("subscription-userinfo", "upload=1; download=2; total=30"),
            ("content-disposition", "attachment; filename=Airport.yaml"),
            ("profile-update-interval", "6"),
        ],
        b"proxies: []\nrules: ['MATCH,DIRECT']\n",
    )));
    let r = reply.clone();
    let (addr, _) = serve(move |_| r.lock().clone()).await;

    let e = profiles.import_url("ftp://example.com/sub".into(), ImportOptions::default()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Download);

    // 还没有当前订阅：导入后直接使用
    let outcome = profiles.import_url(format!("http://{addr}/sub?token=abc"), ImportOptions::default()).await.unwrap();
    assert_eq!(outcome.strategy, Some(Strategy::Direct));
    assert_eq!(outcome.activation.unwrap().unwrap().strategy, ApplyStrategy::Deferred);
    let uid = outcome.uid;
    let snapshot = profiles.get();
    let item = snapshot.find(&uid).unwrap().clone();
    assert_eq!(snapshot.current.as_ref(), Some(&uid));
    assert_eq!((item.name.as_str(), item.option.update_interval), ("Airport", Some(360)));
    assert_eq!(item.extra.unwrap().total, 30);
    assert_eq!(item.option.chain().count(), 5);
    for (_, companion) in item.option.chain() {
        let companion = snapshot.find(companion).unwrap();
        assert_eq!(read(&f.paths.profile_file(&companion.file)), companion.kind.template());
    }
    assert_eq!(f.service.current().unwrap().profile_uid.as_ref(), Some(&uid));

    // 更新当前订阅：旧版本保留为 .prev，新配置重新应用；响应头没有的信息保持原样
    let path = f.paths.profile_file(&item.file);
    *reply.lock() = response("200 OK", &[], b"proxies: []\nrules: ['MATCH,REJECT']\n");
    drain(&mut f.events);
    let updated = profiles.update(uid.clone(), UpdateOptions::default()).await.unwrap();
    assert_eq!(updated.applied.unwrap().strategy, ApplyStrategy::Deferred);
    assert!(read(&path).contains("REJECT"));
    assert!(read(&with_suffix(&path, ".prev")).contains("DIRECT"));
    assert!(f.service.current().unwrap().yaml.contains("MATCH,REJECT"));
    let item = profiles.get().find(&uid).unwrap().clone();
    assert_eq!((item.option.update_interval, item.extra.unwrap().total), (Some(360), 30));
    let events = drain(&mut f.events);
    assert!(matches!(events.first(), Some(CoreEvent::ProfileTaskStarted { .. })), "{events:?}");
    assert!(matches!(events.last(), Some(CoreEvent::ProfileTaskFinished { result: Ok(()), .. })), "{events:?}");

    // 新内容不是 Clash 配置：不保存，错误留在状态里
    *reply.lock() = response("200 OK", &[], b"port: 1\n");
    let e = profiles.update(uid.clone(), UpdateOptions::default()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ProfileInvalid);
    assert!(read(&path).contains("REJECT"));
    let status = profiles.status().borrow()[&uid].clone();
    assert!(!status.running);
    assert_eq!(status.last_error.unwrap().kind, ErrorKind::ProfileInvalid);

    // 已经有当前订阅：新建的不会被使用
    let local = profiles.create_local(ImportOptions::default()).await.unwrap();
    assert!(local.activation.is_none());
    let merge = item.option.merge.clone().unwrap();
    for in_use in [uid.clone(), merge.clone(), Uid::from(GLOBAL_MERGE)] {
        let e = profiles.delete(in_use.clone()).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ProfileInUse, "{in_use}");
    }
    let e = profiles.set_current(merge.clone()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported);

    profiles.set_current(local.uid.clone()).await.unwrap();
    assert_eq!(f.service.current().unwrap().profile_uid.as_ref(), Some(&local.uid));
    assert_eq!(profiles.set_current(local.uid.clone()).await.unwrap().strategy, ApplyStrategy::Noop);

    profiles.delete(uid.clone()).await.unwrap();
    let snapshot = profiles.get();
    assert!(snapshot.find(&uid).is_none() && snapshot.find(&merge).is_none());
    assert!(!path.exists() && !with_suffix(&path, ".prev").exists());
    assert!(!profiles.status().borrow().contains_key(&uid));
    assert_eq!(profiles.delete(uid).await.unwrap_err().kind, ErrorKind::ProfileNotFound);
}

#[tokio::test]
async fn edit_content_meta_and_selections() {
    let f = setup();
    let profiles = service(&f);
    let a = profiles.create_local(ImportOptions { name: Some("A".into()), ..Default::default() }).await.unwrap();
    assert!(a.activation.unwrap().is_ok());
    let b = profiles.create_local(ImportOptions::default()).await.unwrap();
    let item = profiles.get().find(&a.uid).unwrap().clone();
    let merge = item.option.merge.clone().unwrap();

    // 语法错误：不保存
    let e = profiles.save_content(a.uid.clone(), "a: [".into()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ProfileInvalid);
    assert_eq!(profiles.read_content(a.uid.clone()).await.unwrap(), ProfileKind::Local.template());

    // 当前订阅的增强项：重新生成并应用
    let report = profiles.save_content(merge.clone(), "custom-key: 1\n".into()).await.unwrap();
    assert_eq!(report.unwrap().strategy, ApplyStrategy::Deferred);
    assert_eq!(f.service.current().unwrap().config["custom-key"], Value::from(1));
    // 别的订阅：只保存
    assert!(profiles.save_content(b.uid.clone(), "proxies: []\n".into()).await.unwrap().is_none());
    assert_eq!(profiles.read_content(b.uid.clone()).await.unwrap(), "proxies: []\n");

    let script = item.option.script.clone().unwrap();
    std::fs::remove_file(f.paths.profile_file(&profiles.get().find(&script).unwrap().file)).unwrap();
    assert_eq!(profiles.read_content(script).await.unwrap(), ProfileKind::Script.template());

    // 选择记在内核正在用的订阅上，同一组只留最后一次
    profiles.record_selection("G", "x");
    profiles.record_selection("G", "y");
    profiles.record_selection("H", "z");
    profiles.flush_selections().await;
    let item = profiles.get().find(&a.uid).unwrap().clone();
    let selected: Vec<_> = item.selected.iter().map(|s| (s.name.as_str(), s.now.as_str())).collect();
    assert_eq!(selected, [("G", "y"), ("H", "z")]);

    // 修改选项时增强项的绑定不变
    let patch = MetaPatch {
        name: Some("Renamed".into()),
        desc: Some(Some("note".into())),
        option: Some(ProfileOption { update_interval: Some(5), ..Default::default() }),
        ..Default::default()
    };
    profiles.patch_meta(a.uid.clone(), patch).await.unwrap();
    let patched = profiles.get().find(&a.uid).unwrap().clone();
    assert_eq!((patched.name.as_str(), patched.desc.as_deref()), ("Renamed", Some("note")));
    assert_eq!(patched.option.update_interval, Some(5));
    assert_eq!(patched.option.chain().collect::<Vec<_>>(), item.option.chain().collect::<Vec<_>>());
    let e = profiles
        .patch_meta(a.uid.clone(), MetaPatch { url: Some("file:///etc/passwd".into()), ..Default::default() })
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Download);

    profiles.reorder(vec![b.uid.clone()]).await.unwrap();
    assert_eq!(profiles.get().items[0].uid, b.uid);
}

#[tokio::test]
async fn try_script_uses_the_owner_profile() {
    let f = setup();
    let globals = f.profiles.update(|p| drop(p.ensure_globals())).await.unwrap().new;
    for item in &globals.items {
        std::fs::write(f.paths.profile_file(&item.file), item.kind.template()).unwrap();
    }
    let profiles = service(&f);
    let a = profiles.create_local(ImportOptions { name: Some("A".into()), ..Default::default() }).await.unwrap();
    let b = profiles.create_local(ImportOptions { name: Some("B".into()), ..Default::default() }).await.unwrap();
    profiles.save_content(b.uid.clone(), "b-key: 1\n".into()).await.unwrap();
    let b_script = profiles.get().find(&b.uid).unwrap().option.script.clone().unwrap();

    // 不是当前订阅的脚本：用它所属的订阅
    let code = "function main(c, name) { console.log(name, c['b-key']); c.added = true; return c; }";
    let trial = profiles.try_script(b_script.clone(), code.into()).await.unwrap();
    assert_eq!(trial.logs[0].message, "B 1");
    assert!(trial.result.unwrap().contains("added: true"));
    assert_eq!(trial.changes.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["added"]);
    // 不写文件，不切换订阅
    assert_eq!(profiles.read_content(b_script).await.unwrap(), ProfileKind::Script.template());
    assert_eq!(f.service.current().unwrap().profile_uid.as_ref(), Some(&a.uid));

    // 全局脚本：用当前订阅
    let trial = profiles.try_script(GLOBAL_SCRIPT.into(), "function main(c, name) { throw name; }".into()).await;
    assert!(trial.unwrap().result.unwrap_err().to_string().starts_with("\"A\""));

    let merge = profiles.get().find(&a.uid).unwrap().option.merge.clone().unwrap();
    let e = profiles.try_script(merge, code.into()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ProfileInvalid);
}

#[tokio::test]
async fn seq_context_reads_the_owner_profile() {
    let f = setup();
    let profiles = service(&f);
    let a = profiles.create_local(ImportOptions { name: Some("A".into()), ..Default::default() }).await.unwrap();
    let b = profiles.create_local(ImportOptions { name: Some("B".into()), ..Default::default() }).await.unwrap();
    let body = "proxies: [{name: n1, type: socks5, server: 127.0.0.1, port: 1}]\n\
                proxy-groups: [{name: G, type: select, proxies: [n1]}]\n\
                rule-providers: {rp: {type: inline, behavior: domain, payload: [a.com]}}\n\
                rules: ['DOMAIN,a.com,G', 'MATCH,DIRECT']\n";
    profiles.save_content(b.uid.clone(), body.into()).await.unwrap();
    let option = profiles.get().find(&b.uid).unwrap().option.clone();
    // 其他增强项的修改也反映在名字里
    let groups = option.groups.clone().unwrap();
    profiles.save_content(groups, "append: [{name: H, type: select, proxies: [DIRECT]}]\n".into()).await.unwrap();

    // 不是当前订阅也用它自己的订阅文件
    let rules = option.rules.clone().unwrap();
    let context = profiles.seq_context(rules).await.unwrap();
    assert_eq!(context.text, ProfileKind::Rules.template());
    assert_eq!(context.original, [Value::from("DOMAIN,a.com,G"), Value::from("MATCH,DIRECT")]);
    assert_eq!(context.names.proxies, ["n1"]);
    assert_eq!(context.names.groups, ["G", "H"]);
    assert_eq!(context.names.rule_providers, ["rp"]);
    assert_eq!(f.service.current().unwrap().profile_uid.as_ref(), Some(&a.uid));

    let context = profiles.seq_context(option.proxies.clone().unwrap()).await.unwrap();
    assert_eq!(yaml::name_of(&context.original[0]), Some("n1"));

    let e = profiles.seq_context(option.merge.clone().unwrap()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ProfileInvalid);
}

#[tokio::test]
async fn import_file_copies_content() {
    let f = setup();
    let profiles = service(&f);
    let source = f._tmp.path().join("My Config.yaml");
    std::fs::write(&source, "\u{feff}proxies: []\n").unwrap();
    let outcome = profiles.import_file(source.clone(), ImportOptions::default()).await.unwrap();
    assert_eq!(profiles.get().find(&outcome.uid).unwrap().name, "My Config");

    // 导入的是副本，之后修改原文件不影响它；不是 Clash 配置的文件不能导入
    std::fs::write(&source, "port: 1\n").unwrap();
    assert_eq!(profiles.read_content(outcome.uid).await.unwrap(), "proxies: []\n");
    let e = profiles.import_file(source, ImportOptions::default()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ProfileInvalid);
    assert_eq!(profiles.get().items.len(), 6);
}
