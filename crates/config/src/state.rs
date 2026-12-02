//! state.yaml：应用自己记录的运行状态，不是用户设置。

use serde::{Deserialize, Serialize};
use serde_yaml_ng::Mapping;

use crate::settings::Page;
use crate::store::Persist;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct AppState {
    pub window: Option<WindowState>,
    pub last_page: Option<Page>,
    /// 上次退出时内核是否在运行，用于下次启动时恢复。第一次启动时为 true。
    pub running: bool,
    /// PAC 服务第一次随机分配的端口，之后一直复用
    pub pac_port: Option<u16>,
    /// 接管系统代理期间的记录。不为空说明系统代理可能还指向本应用（包括上次异常退出）。
    pub sysproxy: Option<SysProxyRecord>,
    /// 用户选择跳过的应用版本
    pub skipped_version: Option<String>,
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            window: None,
            last_page: None,
            running: true,
            pac_port: None,
            sysproxy: None,
            skipped_version: None,
            unknown: Mapping::new(),
        }
    }
}

impl Persist for AppState {
    const VERSION: u32 = 1;
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct WindowState {
    pub width: f32,
    pub height: f32,
    pub x: f32,
    pub y: f32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SysProxyRecord {
    /// 接管前的系统设置，关闭时恢复
    pub prev: SavedProxy,
    /// 最近一次写入系统的设置，用来判断系统设置是否仍然指向本应用
    pub applied: SavedProxy,
}

/// 系统代理设置的副本，字段与 `cg_platform::sysproxy::OsProxyState` 一一对应
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SavedProxy {
    pub manual: bool,
    pub server: String,
    pub bypass: Vec<String>,
    pub pac: bool,
    pub pac_url: String,
    pub auto_detect: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_keep_the_core_running() {
        let state: AppState = serde_yaml_ng::from_str("last-page: proxies\n").unwrap();
        assert!(state.running);
        let state: AppState = serde_yaml_ng::from_str("running: false\nfuture-key: 1\n").unwrap();
        assert!(!state.running);
        assert_eq!(state.unknown.len(), 1);
    }
}
