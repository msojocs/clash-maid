//! 应用级命令（docs/06-ui.md §6）：托盘、快捷键、`--action` 都转成 [`Command`] 再执行

use cg_config::settings::Page;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    Quit,
    ShowWindow,
    ToggleWindow,
    CloseMainWindow,
    ToggleSystemProxy,
    ToggleTun,
    /// 系统代理守护暂停后重新开始（系统通知上的按钮）
    ResumeSysproxyGuard,
    /// 打开安装服务的确认对话框（TUN 不可用时通知上的按钮）
    InstallService,
    /// 打开接管服务的确认对话框（服务被另一个用户占用时通知上的按钮）
    TakeOverService,
    ModeRule,
    ModeGlobal,
    ModeDirect,
    RestartCore,
    ReloadConfig,
    UpdateCurrentProfile,
    UpdateAllProfiles,
    CloseAllConnections,
    CopyProxyEnv,
    Go(Page),
}

impl Command {
    pub const ALL: [Command; 26] = [
        Command::Quit,
        Command::ShowWindow,
        Command::ToggleWindow,
        Command::CloseMainWindow,
        Command::ToggleSystemProxy,
        Command::ToggleTun,
        Command::ResumeSysproxyGuard,
        Command::InstallService,
        Command::TakeOverService,
        Command::ModeRule,
        Command::ModeGlobal,
        Command::ModeDirect,
        Command::RestartCore,
        Command::ReloadConfig,
        Command::UpdateCurrentProfile,
        Command::UpdateAllProfiles,
        Command::CloseAllConnections,
        Command::CopyProxyEnv,
        Command::Go(Page::Home),
        Command::Go(Page::Proxies),
        Command::Go(Page::Profiles),
        Command::Go(Page::Connections),
        Command::Go(Page::Rules),
        Command::Go(Page::Logs),
        Command::Go(Page::Tests),
        Command::Go(Page::Settings),
    ];

    /// 命令行 `--action` 使用的名字
    pub fn name(self) -> &'static str {
        match self {
            Command::Quit => "quit",
            Command::ShowWindow => "show-window",
            Command::ToggleWindow => "toggle-window",
            Command::CloseMainWindow => "close-main-window",
            Command::ToggleSystemProxy => "toggle-system-proxy",
            Command::ToggleTun => "toggle-tun",
            Command::ResumeSysproxyGuard => "resume-sysproxy-guard",
            Command::InstallService => "install-service",
            Command::TakeOverService => "take-over-service",
            Command::ModeRule => "mode-rule",
            Command::ModeGlobal => "mode-global",
            Command::ModeDirect => "mode-direct",
            Command::RestartCore => "restart-core",
            Command::ReloadConfig => "reload-config",
            Command::UpdateCurrentProfile => "update-current-profile",
            Command::UpdateAllProfiles => "update-all-profiles",
            Command::CloseAllConnections => "close-all-connections",
            Command::CopyProxyEnv => "copy-proxy-env",
            Command::Go(Page::Home) => "go-home",
            Command::Go(Page::Proxies) => "go-proxies",
            Command::Go(Page::Profiles) => "go-profiles",
            Command::Go(Page::Connections) => "go-connections",
            Command::Go(Page::Rules) => "go-rules",
            Command::Go(Page::Logs) => "go-logs",
            Command::Go(Page::Tests) => "go-tests",
            Command::Go(Page::Settings) => "open-settings",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique() {
        for command in Command::ALL {
            assert_eq!(Command::from_name(command.name()), Some(command));
        }
        let mut names: Vec<_> = Command::ALL.iter().map(|c| c.name()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), Command::ALL.len());
        assert_eq!(Command::from_name("bogus"), None);
    }
}
