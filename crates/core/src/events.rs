//! 广播给 UI 的一次性事件（通知、提示）。持续的状态走各服务的 `watch` 快照。

use cg_config::Uid;

use crate::core::manager::ApplyReport;
use crate::error::CoreError;
use crate::updater::AppUpdate;

#[derive(Clone, Debug)]
pub enum CoreEvent {
    /// 内核意外退出，即将自动重启
    CoreCrashed {
        error: CoreError,
        attempt: u32,
    },
    /// 多次重启失败，放弃自动恢复
    CoreFailed {
        error: CoreError,
        last_output: Vec<String>,
    },
    /// 崩溃之后自动重启成功
    CoreRecovered,
    /// 设置开启了 TUN，但没有权限，本次运行时配置关掉了 TUN
    TunUnavailable,
    /// 当前订阅定义了自己的 DNS，覆写前需要用户确认
    DnsOverrideNeedsConfirmation {
        uid: Uid,
        fingerprint: String,
        previously_confirmed: bool,
    },
    ProfileTaskStarted {
        uid: Uid,
    },
    ProfileTaskFinished {
        uid: Uid,
        /// 定时更新（不是用户发起的）
        scheduled: bool,
        result: Result<(), CoreError>,
    },
    ConfigApplied(ApplyReport),
    /// 定时检查发现了用户没有跳过的新版本
    AppUpdateAvailable(Box<AppUpdate>),
    Notice(Notice),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// 文案由 UI 根据 `key` 翻译，`detail` 原样附在后面
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub key: &'static str,
    pub detail: String,
}

impl Notice {
    pub fn new(level: NoticeLevel, key: &'static str, detail: impl Into<String>) -> Self {
        Self { level, key, detail: detail.into() }
    }
}
