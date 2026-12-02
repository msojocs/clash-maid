//! 测试用的假内核与开发目录

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use cg_service_ipc::{ControllerAddr, CoreChannel, RuntimeBundle};
use tokio::net::UnixListener;

use crate::layout::Layout;
use crate::users::UserId;
use crate::{controller, manifest};

/// `-v` 报告版本；`-t` 时配置里有 bad 就报错；运行时打印配置，工作目录里出现 crash 文件时删掉它并以 2 退出
pub const FAKE_CORE: &str = r#"#!/bin/sh
case "$1" in
-v) echo 'Mihomo Meta v1.2.3 linux amd64'; exit 0 ;;
-t) if grep -q bad "$5"; then echo 'level=fatal msg="bad config"'; fi; exit 0 ;;
esac
echo "running $(cat "$4")"
trap 'exit 0' TERM
while :; do
  if [ -e crash ]; then rm crash; echo boom; exit 2; fi
  sleep 0.05
done
"#;

/// 在 `root` 下建开发目录并安装假内核
pub async fn layout_with_core(root: &Path) -> Layout {
    let layout = Layout::dev(root);
    let from = root.join("download");
    std::fs::write(&from, FAKE_CORE).unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sha = manifest::sha256_file(&from).unwrap();
    manifest::install(&layout, CoreChannel::Stable, &from, &sha).await.unwrap();
    layout
}

/// 假内核不能监听 socket，由测试代为创建控制器
pub fn controller(layout: &Layout, user: &UserId) -> UnixListener {
    let ControllerAddr::Unix(path) = controller::prepare(layout, user).unwrap() else { unreachable!() };
    UnixListener::bind(path).unwrap()
}

pub fn bundle(config: &str) -> RuntimeBundle {
    RuntimeBundle { config_yaml: config.as_bytes().to_vec(), files: Vec::new() }
}

/// 轮询直到 `done` 成立，最多 5 秒
pub async fn wait_until(mut done: impl FnMut() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}
