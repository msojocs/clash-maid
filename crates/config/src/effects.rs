//! 设置变更的副作用（docs/04-config.md §5）。

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Effects: u32 {
        /// 重新生成运行时配置，由 CoreManager 决定用 Patch 还是 Reload
        const RUNTIME_CONFIG = 1 << 0;
        /// 内核渠道、运行模式、控制器地址发生变化
        const RESTART_CORE   = 1 << 1;
        /// 重新应用系统代理（地址、绕过列表、PAC）
        const SYSPROXY       = 1 << 2;
        const SYSPROXY_GUARD = 1 << 3;
        const PAC_SERVER     = 1 << 4;
        const AUTOSTART      = 1 << 5;
        const HOTKEYS        = 1 << 6;
        /// 托盘菜单或图标
        const TRAY           = 1 << 7;
        const THEME          = 1 << 8;
        const LANGUAGE       = 1 << 9;
        /// 订阅更新、自动测速、定时备份、检查更新
        const SCHEDULER      = 1 << 10;
        /// 应用日志级别与轮转
        const LOGGING        = 1 << 11;
    }
}

impl Effects {
    /// 失败时需要回滚设置的副作用（docs/04-config.md §5 第 3 条）
    pub const TRANSACTIONAL: Self = Self::RUNTIME_CONFIG
        .union(Self::RESTART_CORE)
        .union(Self::SYSPROXY)
        .union(Self::AUTOSTART)
        .union(Self::HOTKEYS);
}

/// 为设置分组生成 `fn effects(old, new) -> Effects`。每个字段都必须列出，
/// 没有副作用的写 `[]`；测试会检查列表与序列化出的字段是否一致。
///
/// ```ignore
/// effects_table! {
///     GeneralSettings {
///         language => [LANGUAGE, TRAY],
///         silent_start => [],
///     }
/// }
/// ```
macro_rules! effects_table {
    ($ty:ident { $($field:ident => [$($flag:ident),* $(,)?]),* $(,)? }) => {
        impl $ty {
            pub fn effects(old: &Self, new: &Self) -> $crate::effects::Effects {
                #[allow(unused_mut)]
                let mut effects = $crate::effects::Effects::empty();
                $(
                    if old.$field != new.$field {
                        effects |= $crate::effects::Effects::empty() $(.union($crate::effects::Effects::$flag))*;
                    }
                )*
                effects
            }

            #[cfg(test)]
            pub(crate) const EFFECT_FIELDS: &'static [&'static str] = &[$(stringify!($field)),*];
        }
    };
}

pub(crate) use effects_table;
