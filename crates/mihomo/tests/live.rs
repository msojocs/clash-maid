//! 用真实的 mihomo 跑一遍客户端。找不到内核二进制时跳过。
//! 指定内核：`MIHOMO_BIN=/path/to/mihomo cargo test -p cm-mihomo --test live`

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use cm_mihomo::{Delay, DelayTest, Endpoint, LogLevel, MihomoClient, MihomoError, ProxyKind, TunnelMode};
use futures::StreamExt;

const GROUP: &str = "PROXY 选择";
const ODD_NODE: &str = "节点 / 斜杠 🚀 100%";

fn find_mihomo() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MIHOMO_BIN") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| ["mihomo", "verge-mihomo"].map(|name| dir.join(name)))
        .find(|p| p.is_file())
}

fn write_config(dir: &Path) -> PathBuf {
    let config = format!(
        r#"mode: rule
log-level: debug
ipv6: false
proxies:
  - {{ name: "direct-a", type: direct }}
  - {{ name: "{ODD_NODE}", type: direct }}
proxy-groups:
  - {{ name: "{GROUP}", type: select, proxies: ["direct-a", "{ODD_NODE}", DIRECT] }}
rules:
  - DOMAIN-SUFFIX,example.com,DIRECT
  - MATCH,{GROUP}
"#
    );
    let path = dir.join("config.yaml");
    std::fs::write(&path, config).unwrap();
    path
}

struct Kernel(tokio::process::Child);

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.0.start_kill();
    }
}

/// 控制器先于配置启动：等 GLOBAL 组出现，说明代理已经加载
async fn wait_ready(client: &MihomoClient) {
    for _ in 0..100 {
        if client.version().await.is_ok() && client.proxies().await.is_ok_and(|p| p.contains_key("GLOBAL")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mihomo did not become ready");
}

#[tokio::test]
async fn live_mihomo() {
    let Some(bin) = find_mihomo() else {
        eprintln!("skipped: mihomo binary not found (set MIHOMO_BIN)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let sock = dir.path().join("m.sock");
    let child = tokio::process::Command::new(&bin)
        .arg("-d")
        .arg(dir.path())
        .arg("-f")
        .arg(&config)
        .arg("-ext-ctl-unix")
        .arg(&sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _kernel = Kernel(child);

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = MihomoClient::new(Endpoint::Unix(sock.clone())).unwrap();
    wait_ready(&client).await;

    // 基础
    let version = client.version().await.unwrap();
    assert!(version.meta, "{version:?}");
    let configs = client.configs().await.unwrap();
    assert_eq!(configs.mode, TunnelMode::Rule);

    // 先订阅日志，后面的操作会产生日志
    let mut logs = client.logs(LogLevel::Debug).await.unwrap();

    // 代理与百分号编码
    let proxies = client.proxies().await.unwrap();
    let group = &proxies[GROUP];
    assert_eq!(group.kind, ProxyKind::Selector);
    assert_eq!(group.all, ["direct-a", ODD_NODE, "DIRECT"]);
    assert!(proxies["GLOBAL"].all.iter().any(|n| n == GROUP));

    client.select(GROUP, ODD_NODE).await.unwrap();
    let group = client.proxy(GROUP).await.unwrap();
    assert_eq!(group.now.as_deref(), Some(ODD_NODE));
    let node = client.proxy(ODD_NODE).await.unwrap();
    assert_eq!(node.name, ODD_NODE);

    let err = client.select(GROUP, "no-such-node").await.unwrap_err();
    assert!(matches!(err, MihomoError::Api { status: 400, .. }), "{err:?}");
    let err = client.proxy("no-such-group").await.unwrap_err();
    assert_eq!(err.status(), Some(404));

    // 连到一个关闭的本地端口：应当是“失败”或“超时”，而不是错误
    let test = DelayTest::new("http://127.0.0.1:9/", Duration::from_millis(1500));
    let delay = client.proxy_delay("direct-a", &test).await.unwrap();
    assert!(matches!(delay, Delay::Failed(_) | Delay::Timeout), "{delay:?}");

    // 热修改与重载
    client.patch_configs(&serde_json::json!({ "mode": "global" })).await.unwrap();
    assert_eq!(client.configs().await.unwrap().mode, TunnelMode::Global);
    client.reload_configs(&config, true).await.unwrap();
    assert_eq!(client.configs().await.unwrap().mode, TunnelMode::Rule);

    // 规则
    let rules = client.rules().await.unwrap();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].payload, "example.com");
    client.disable_rules(&[(0, true)]).await.unwrap();
    let rules = client.rules().await.unwrap();
    assert!(rules[0].extra.as_ref().is_some_and(|e| e.disabled));

    // Provider、连接、缓存
    let providers = client.proxy_providers().await.unwrap();
    assert!(providers.values().all(|p| p.is_compatible()));
    assert!(client.rule_providers().await.unwrap().is_empty());
    assert!(client.connections().await.unwrap().connections.is_empty());
    client.close_all_connections().await.unwrap();
    client.flush_dns().await.unwrap();

    // 流
    let traffic = tokio::time::timeout(Duration::from_secs(3), client.traffic().await.unwrap().next())
        .await
        .expect("traffic within 3s")
        .expect("stream open")
        .unwrap();
    assert_eq!(traffic.up, 0);
    let memory = tokio::time::timeout(Duration::from_secs(3), client.memory().await.unwrap().next())
        .await
        .expect("memory within 3s")
        .expect("stream open")
        .unwrap();
    assert_eq!(memory.inuse, 0, "mihomo always sends 0 first");
    let snapshot = tokio::time::timeout(
        Duration::from_secs(3),
        client.connections_stream(Duration::from_millis(500)).await.unwrap().next(),
    )
    .await
    .expect("connections within 3s")
    .expect("stream open")
    .unwrap();
    assert!(snapshot.connections.is_empty());

    let log = tokio::time::timeout(Duration::from_secs(3), logs.next())
        .await
        .expect("a log line within 3s")
        .expect("stream open")
        .unwrap();
    assert!(!log.payload.is_empty());

    // 内核退出后流应当结束，请求应当报告连接错误
    drop(_kernel);
    let mut traffic = client.traffic().await.ok();
    if let Some(s) = traffic.as_mut() {
        let end = tokio::time::timeout(Duration::from_secs(3), s.next()).await.expect("stream ends");
        assert!(end.is_none() || end.is_some_and(|r| r.is_err()));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let err = client.version().await.unwrap_err();
    assert!(err.is_connect(), "{err:?}");
}
