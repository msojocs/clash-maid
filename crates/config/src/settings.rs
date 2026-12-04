//! settings.yaml：分组的强类型应用设置（docs/04-config.md §3.1）。
//!
//! 每个字段都有默认值，缺少的字段自动补齐。某个分组或枚举字段的值非法时只回退这一项，
//! 不让整个文件失效；未识别的顶层键保存在 `unknown` 中原样写回。

use std::collections::BTreeMap;

use base64::Engine;
use rand::Rng;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::effects::{Effects, effects_table};
use crate::store::Persist;

/// 内置的默认 PAC 内容
pub const DEFAULT_PAC: &str = include_str!("../assets/default.pac");

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct AppSettings {
    #[serde(deserialize_with = "lenient")]
    pub general: GeneralSettings,
    #[serde(deserialize_with = "lenient")]
    pub system_proxy: SysProxySettings,
    #[serde(deserialize_with = "lenient")]
    pub tun: TunSettings,
    #[serde(deserialize_with = "lenient")]
    pub core: CoreSettings,
    #[serde(deserialize_with = "lenient")]
    pub dns: DnsSettings,
    #[serde(deserialize_with = "lenient")]
    pub latency: LatencySettings,
    #[serde(deserialize_with = "lenient")]
    pub ui: UiSettings,
    #[serde(deserialize_with = "lenient")]
    pub tray: TraySettings,
    #[serde(deserialize_with = "lenient")]
    pub hotkeys: HotkeySettings,
    #[serde(deserialize_with = "lenient")]
    pub backup: BackupSettings,
    #[serde(deserialize_with = "lenient")]
    pub logging: LoggingSettings,
    #[serde(deserialize_with = "lenient")]
    pub behavior: BehaviorSettings,
    /// 未识别的键，便于降级后再升级时不丢数据
    #[serde(flatten)]
    pub unknown: Mapping,
}

impl AppSettings {
    pub fn effects(old: &Self, new: &Self) -> Effects {
        GeneralSettings::effects(&old.general, &new.general)
            | SysProxySettings::effects(&old.system_proxy, &new.system_proxy)
            | TunSettings::effects(&old.tun, &new.tun)
            | CoreSettings::effects(&old.core, &new.core)
            | ExternalController::effects(&old.core.external_controller, &new.core.external_controller)
            | DnsSettings::effects(&old.dns, &new.dns)
            | LatencySettings::effects(&old.latency, &new.latency)
            | UiSettings::effects(&old.ui, &new.ui)
            | TraySettings::effects(&old.tray, &new.tray)
            | HotkeySettings::effects(&old.hotkeys, &new.hotkeys)
            | BackupSettings::effects(&old.backup, &new.backup)
            | LoggingSettings::effects(&old.logging, &new.logging)
            | BehaviorSettings::effects(&old.behavior, &new.behavior)
    }
}

impl Persist for AppSettings {
    const VERSION: u32 = 1;

    fn validate(&self) -> Result<(), String> {
        let ec = &self.core.external_controller;
        if ec.enable {
            parse_listen(&ec.listen).map_err(|e| format!("external controller address {:?}: {e}", ec.listen))?;
        }
        if self.system_proxy.guard_interval == 0 {
            return Err("system proxy guard interval must be at least 1 second".into());
        }
        if self.system_proxy.host.trim().is_empty() {
            return Err("system proxy host must not be empty".into());
        }
        if self.latency.timeout_ms == 0 || self.latency.concurrency == 0 {
            return Err("latency timeout and concurrency must be positive".into());
        }
        if self.latency.auto_detect_interval == 0 {
            return Err("auto latency test interval must be at least 1 minute".into());
        }
        if self.logging.max_files == 0 || self.logging.max_file_mb == 0 {
            return Err("log rotation limits must be positive".into());
        }
        Ok(())
    }
}

/// `host:port` 或 `:port`，端口不能为 0
pub fn parse_listen(listen: &str) -> Result<(&str, u16), String> {
    let (host, port) = listen.rsplit_once(':').ok_or("missing port")?;
    let port: u16 = port.parse().map_err(|_| format!("invalid port {port:?}"))?;
    if port == 0 {
        return Err("port must not be 0".into());
    }
    Ok((host.trim_start_matches('[').trim_end_matches(']'), port))
}

/// 随机的控制器密钥：32 字节，base64url 不带填充
pub fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

// ---------------------------------------------------------------------------
// general

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GeneralSettings {
    /// `None` 表示跟随系统
    pub language: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub theme: Theme,
    /// 浅色、深色模式各用的主题（GPUI Kit 主题的名字），`None` 或找不到时用内置主题
    pub light_theme: Option<String>,
    pub dark_theme: Option<String>,
    /// 强调色 `#RRGGBB`，替换主题的主色
    pub accent_color: Option<String>,
    /// 界面字体和等宽字体的名字，`None` 用主题的或系统的
    pub font_family: Option<String>,
    pub mono_font_family: Option<String>,
    /// 界面字号（像素），整个界面随它缩放；`None` 用主题的
    #[serde(deserialize_with = "lenient")]
    pub font_size: Option<u8>,
    #[serde(deserialize_with = "lenient")]
    pub start_page: Page,
    pub silent_start: bool,
    pub autostart: bool,
    #[serde(deserialize_with = "lenient")]
    pub close_behavior: CloseBehavior,
    pub auto_check_update: bool,
    #[serde(deserialize_with = "lenient")]
    pub update_channel: UpdateChannel,
    /// “复制终端代理命令”使用的格式
    #[serde(deserialize_with = "lenient")]
    pub env_type: EnvType,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            language: None,
            theme: Theme::default(),
            light_theme: None,
            dark_theme: None,
            accent_color: None,
            font_family: None,
            mono_font_family: None,
            font_size: None,
            start_page: Page::default(),
            silent_start: false,
            autostart: false,
            close_behavior: CloseBehavior::default(),
            auto_check_update: true,
            update_channel: UpdateChannel::default(),
            env_type: EnvType::default(),
        }
    }
}

effects_table! {
    GeneralSettings {
        language => [LANGUAGE, TRAY],
        theme => [THEME],
        light_theme => [THEME],
        dark_theme => [THEME],
        accent_color => [THEME],
        font_family => [THEME],
        mono_font_family => [THEME],
        font_size => [THEME],
        start_page => [],
        silent_start => [],
        autostart => [AUTOSTART],
        close_behavior => [],
        auto_check_update => [SCHEDULER],
        update_channel => [SCHEDULER],
        env_type => [],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Page {
    #[default]
    Home,
    Proxies,
    Profiles,
    Connections,
    Rules,
    Logs,
    Tests,
    Settings,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Home,
        Page::Proxies,
        Page::Profiles,
        Page::Connections,
        Page::Rules,
        Page::Logs,
        Page::Tests,
        Page::Settings,
    ];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloseBehavior {
    /// 关闭窗口只销毁窗口，应用常驻托盘
    #[default]
    ToTray,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Alpha,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvType {
    Bash,
    Cmd,
    Powershell,
    Nushell,
    Fish,
}

impl Default for EnvType {
    fn default() -> Self {
        if cfg!(windows) { Self::Powershell } else { Self::Bash }
    }
}

// ---------------------------------------------------------------------------
// system_proxy

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SysProxySettings {
    pub enable: bool,
    /// 定期检查系统代理是否被其他程序改掉
    pub guard: bool,
    /// 守护检查间隔，秒
    pub guard_interval: u32,
    /// 写入系统代理的主机名
    pub host: String,
    /// 自定义绕过列表，与默认列表的组合方式见 docs/07-platform.md §2
    pub bypass: Vec<String>,
    pub use_default_bypass: bool,
    pub pac: bool,
    pub pac_content: String,
}

impl Default for SysProxySettings {
    fn default() -> Self {
        Self {
            enable: false,
            guard: false,
            guard_interval: 30,
            host: "127.0.0.1".into(),
            bypass: Vec::new(),
            use_default_bypass: true,
            pac: false,
            pac_content: DEFAULT_PAC.into(),
        }
    }
}

effects_table! {
    SysProxySettings {
        enable => [SYSPROXY, TRAY],
        guard => [SYSPROXY_GUARD],
        guard_interval => [SYSPROXY_GUARD],
        host => [SYSPROXY],
        bypass => [SYSPROXY],
        use_default_bypass => [SYSPROXY],
        pac => [SYSPROXY, PAC_SERVER],
        pac_content => [SYSPROXY, PAC_SERVER],
    }
}

// ---------------------------------------------------------------------------
// tun

/// TUN 的参数本身在 clash-base.yaml 的 `tun` 下
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct TunSettings {
    pub enable: bool,
}

effects_table! {
    TunSettings {
        enable => [RUNTIME_CONFIG, TRAY],
    }
}

// ---------------------------------------------------------------------------
// core

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct CoreSettings {
    #[serde(deserialize_with = "lenient")]
    pub channel: CoreChannel,
    /// 服务可用时优先以服务模式运行内核
    pub prefer_service: bool,
    pub ports: PortSwitches,
    pub external_controller: ExternalController,
    /// 在线面板的 URL 模板，支持 `%host`、`%port`、`%secret`
    pub web_ui_list: Vec<String>,
    /// 用户指定的内核构建变体（如 `compatible`），`None` 时自动选择
    pub core_variant: Option<String>,
}

impl Default for CoreSettings {
    fn default() -> Self {
        Self {
            channel: CoreChannel::default(),
            prefer_service: true,
            ports: PortSwitches::default(),
            external_controller: ExternalController::default(),
            web_ui_list: vec![
                "https://metacubex.github.io/metacubexd/#/setup?http=true&hostname=%host&port=%port&secret=%secret"
                    .into(),
                "https://board.zash.run.place/#/setup?http=true&hostname=%host&port=%port&secret=%secret".into(),
                "https://yacd.metacubex.one/?hostname=%host&port=%port&secret=%secret".into(),
            ],
            core_variant: None,
        }
    }
}

effects_table! {
    CoreSettings {
        channel => [RESTART_CORE],
        prefer_service => [RESTART_CORE],
        ports => [RUNTIME_CONFIG, SYSPROXY, TRAY],
        // 见 ExternalController::effects
        external_controller => [],
        web_ui_list => [],
        core_variant => [RESTART_CORE],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoreChannel {
    #[default]
    Stable,
    Alpha,
}

impl CoreChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
        }
    }
}

/// 各入站端口是否启用。端口号本身在 clash-base.yaml 中。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct PortSwitches {
    pub mixed: bool,
    pub socks: bool,
    pub http: bool,
    /// 仅 Linux
    pub redir: bool,
    /// 仅 Linux
    pub tproxy: bool,
}

impl Default for PortSwitches {
    fn default() -> Self {
        Self { mixed: true, socks: false, http: false, redir: false, tproxy: false }
    }
}

/// 可选的 TCP 控制器，供浏览器中的面板使用。应用自己始终走 unix socket / named pipe。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ExternalController {
    pub enable: bool,
    pub listen: String,
    pub secret: String,
    pub cors_origins: Vec<String>,
    /// 由 mihomo 把面板下载到 `<home>/ui`
    pub external_ui: bool,
    pub external_ui_url: String,
}

impl ExternalController {
    /// 控制器关着的时候改其他字段不影响内核
    pub fn effects(old: &Self, new: &Self) -> Effects {
        if old != new && (old.enable || new.enable) { Effects::RESTART_CORE } else { Effects::empty() }
    }
}

impl Default for ExternalController {
    fn default() -> Self {
        Self {
            enable: false,
            listen: "127.0.0.1:9097".into(),
            secret: String::new(),
            cors_origins: vec![
                "https://metacubex.github.io".into(),
                "https://board.zash.run.place".into(),
                "https://yacd.metacubex.one".into(),
            ],
            external_ui: false,
            external_ui_url: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// dns

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DnsSettings {
    /// 用 dns.yaml 覆写订阅的 DNS
    pub enable_override: bool,
    /// 订阅 uid → 用户确认覆写时的指纹（docs/04-config.md §7）
    pub confirmed: BTreeMap<String, String>,
}

effects_table! {
    DnsSettings {
        enable_override => [RUNTIME_CONFIG],
        confirmed => [RUNTIME_CONFIG],
    }
}

// ---------------------------------------------------------------------------
// latency

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct LatencySettings {
    pub test_url: String,
    pub timeout_ms: u32,
    pub concurrency: u32,
    /// 定时测试当前订阅所有节点的延迟
    pub auto_detect: bool,
    /// 分钟
    pub auto_detect_interval: u32,
}

impl Default for LatencySettings {
    fn default() -> Self {
        Self {
            test_url: "https://cp.cloudflare.com/generate_204".into(),
            timeout_ms: 10_000,
            concurrency: 10,
            auto_detect: false,
            auto_detect_interval: 10,
        }
    }
}

effects_table! {
    LatencySettings {
        test_url => [],
        timeout_ms => [],
        concurrency => [],
        auto_detect => [SCHEDULER],
        auto_detect_interval => [SCHEDULER],
    }
}

// ---------------------------------------------------------------------------
// ui

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct UiSettings {
    pub sidebar_collapsed: bool,
    /// 代理页每行的卡片数，0 表示按窗口宽度自动决定
    pub proxy_columns: u8,
    pub group_icons: bool,
    pub traffic_graph: bool,
    pub show_memory: bool,
    #[serde(deserialize_with = "lenient_seq")]
    pub home_cards: Vec<HomeCard>,
    /// 侧栏中显示的页面及顺序
    #[serde(deserialize_with = "lenient_seq")]
    pub menu: Vec<Page>,
    /// “测试”页的网站列表
    pub test_sites: Vec<TestSite>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            sidebar_collapsed: false,
            proxy_columns: 0,
            group_icons: true,
            traffic_graph: true,
            show_memory: true,
            home_cards: HomeCard::ALL.to_vec(),
            menu: Page::ALL.to_vec(),
            test_sites: [
                // 常用网站（参考 Clash Verge Rev 默认测试列表与解锁检测页）
                ("Apple", "https://www.apple.com"),
                ("GitHub", "https://github.com"),
                ("Google", "https://www.google.com"),
                ("YouTube", "https://www.youtube.com"),
                ("ChatGPT", "https://chatgpt.com"),
                ("Claude", "https://claude.ai"),
                ("Gemini", "https://gemini.google.com"),
                ("Netflix", "https://www.netflix.com"),
                ("Disney+", "https://www.disneyplus.com"),
                ("Prime Video", "https://www.primevideo.com"),
                ("Spotify", "https://open.spotify.com"),
                ("TikTok", "https://www.tiktok.com"),
                ("Bilibili", "https://www.bilibili.com"),
                ("Bahamut", "https://ani.gamer.com.tw"),
            ]
            .into_iter()
            .map(|(name, url)| TestSite { name: name.into(), url: url.into() })
            .collect(),
        }
    }
}

effects_table! {
    UiSettings {
        sidebar_collapsed => [],
        proxy_columns => [],
        group_icons => [],
        traffic_graph => [],
        show_memory => [],
        home_cards => [],
        menu => [],
        test_sites => [],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HomeCard {
    Profile,
    CurrentProxy,
    Network,
    Traffic,
    IpInfo,
    System,
}

impl HomeCard {
    pub const ALL: [HomeCard; 6] = [
        HomeCard::Profile,
        HomeCard::CurrentProxy,
        HomeCard::Network,
        HomeCard::Traffic,
        HomeCard::IpInfo,
        HomeCard::System,
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSite {
    pub name: String,
    pub url: String,
}

// ---------------------------------------------------------------------------
// tray

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct TraySettings {
    #[serde(deserialize_with = "lenient")]
    pub click_action: TrayClickAction,
    #[serde(deserialize_with = "lenient")]
    pub proxy_groups: TrayProxyGroups,
    /// 使用 `<data>/icons` 中的自定义图标
    pub custom_icons: bool,
}

effects_table! {
    TraySettings {
        click_action => [TRAY],
        proxy_groups => [TRAY],
        custom_icons => [TRAY],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrayClickAction {
    #[default]
    ToggleWindow,
    ToggleSystemProxy,
    ToggleTun,
    ShowMenu,
}

/// 托盘菜单中代理组的显示方式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrayProxyGroups {
    #[default]
    Submenu,
    Inline,
    Hidden,
}

// ---------------------------------------------------------------------------
// hotkeys

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct HotkeySettings {
    /// 关闭时绑定只在应用窗口有焦点时生效
    pub enable_global: bool,
    /// 通过快捷键或 `--action` 切换开关后提示新状态
    pub notify: bool,
    /// 动作名 → 规范化的按键字符串，例如 `Ctrl+Alt+P`
    pub bindings: BTreeMap<String, String>,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self { enable_global: true, notify: false, bindings: BTreeMap::new() }
    }
}

effects_table! {
    HotkeySettings {
        enable_global => [HOTKEYS],
        notify => [],
        bindings => [HOTKEYS],
    }
}

// ---------------------------------------------------------------------------
// backup

/// WebDAV 密码存放在系统 keyring 中，不写入文件
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct BackupSettings {
    pub webdav_url: String,
    pub webdav_username: String,
    /// 定时备份间隔，小时；0 表示关闭
    pub schedule_hours: u32,
    /// 设置或订阅变化后自动备份
    pub on_change: bool,
    /// 保留的备份份数
    pub keep: u32,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            webdav_url: String::new(),
            webdav_username: String::new(),
            schedule_hours: 0,
            on_change: false,
            keep: 10,
        }
    }
}

effects_table! {
    BackupSettings {
        webdav_url => [],
        webdav_username => [],
        schedule_hours => [SCHEDULER],
        on_change => [],
        keep => [],
    }
}

// ---------------------------------------------------------------------------
// logging

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct LoggingSettings {
    #[serde(deserialize_with = "lenient")]
    pub level: LogLevel,
    pub max_file_mb: u32,
    pub max_files: u32,
    /// 超过天数的日志文件在启动时清理
    pub keep_days: u32,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        Self { level: LogLevel::default(), max_file_mb: 8, max_files: 5, keep_days: 7 }
    }
}

effects_table! {
    LoggingSettings {
        level => [LOGGING],
        max_file_mb => [LOGGING],
        max_files => [LOGGING],
        keep_days => [LOGGING],
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

// ---------------------------------------------------------------------------
// behavior

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct BehaviorSettings {
    /// 切换节点后断开经过该组的旧连接
    pub close_connections_on_switch: bool,
    /// 增强管道第 5 步的内置修正
    pub builtin_enhance: bool,
}

impl Default for BehaviorSettings {
    fn default() -> Self {
        Self { close_connections_on_switch: true, builtin_enhance: true }
    }
}

effects_table! {
    BehaviorSettings {
        close_connections_on_switch => [],
        builtin_enhance => [RUNTIME_CONFIG],
    }
}

// ---------------------------------------------------------------------------
// 宽松反序列化

/// 值非法时回退到默认值，而不是让整个文件解析失败
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_yaml_ng::from_value(value).unwrap_or_else(|e| {
        tracing::warn!("ignoring invalid setting value: {e}");
        T::default()
    }))
}

/// 丢弃序列中无法识别的元素（例如新版本才有的页面）
fn lenient_seq<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let Value::Sequence(items) = Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| {
            serde_yaml_ng::from_value(item).inspect_err(|e| tracing::warn!("ignoring invalid list item: {e}")).ok()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn fields_of<T: Default + Serialize>() -> BTreeSet<String> {
        let Value::Mapping(map) = serde_yaml_ng::to_value(T::default()).unwrap() else { panic!("not a mapping") };
        map.keys().map(|k| k.as_str().unwrap().replace('-', "_")).collect()
    }

    fn check<T: Default + Serialize>(declared: &[&str]) {
        let declared: BTreeSet<String> = declared.iter().map(|s| s.to_string()).collect();
        assert_eq!(fields_of::<T>(), declared, "effects table of {} is incomplete", std::any::type_name::<T>());
    }

    #[test]
    fn effect_tables_cover_every_field() {
        check::<GeneralSettings>(GeneralSettings::EFFECT_FIELDS);
        check::<SysProxySettings>(SysProxySettings::EFFECT_FIELDS);
        check::<TunSettings>(TunSettings::EFFECT_FIELDS);
        check::<CoreSettings>(CoreSettings::EFFECT_FIELDS);
        check::<DnsSettings>(DnsSettings::EFFECT_FIELDS);
        check::<LatencySettings>(LatencySettings::EFFECT_FIELDS);
        check::<UiSettings>(UiSettings::EFFECT_FIELDS);
        check::<TraySettings>(TraySettings::EFFECT_FIELDS);
        check::<HotkeySettings>(HotkeySettings::EFFECT_FIELDS);
        check::<BackupSettings>(BackupSettings::EFFECT_FIELDS);
        check::<LoggingSettings>(LoggingSettings::EFFECT_FIELDS);
        check::<BehaviorSettings>(BehaviorSettings::EFFECT_FIELDS);

        // 每个分组都参与了 AppSettings::effects
        let groups: BTreeSet<String> = fields_of::<AppSettings>();
        assert_eq!(groups.len(), 12);
    }

    #[test]
    fn effects_of_changes() {
        let old = AppSettings::default();
        let mut new = old.clone();
        assert_eq!(AppSettings::effects(&old, &new), Effects::empty());

        new.general.language = Some("zh".into());
        new.core.ports.socks = true;
        assert_eq!(
            AppSettings::effects(&old, &new),
            Effects::LANGUAGE | Effects::TRAY | Effects::RUNTIME_CONFIG | Effects::SYSPROXY
        );

        let mut new = old.clone();
        new.system_proxy.pac_content.push_str("// x");
        assert_eq!(AppSettings::effects(&old, &new), Effects::SYSPROXY | Effects::PAC_SERVER);

        let mut new = old.clone();
        new.ui.proxy_columns = 3;
        assert!(AppSettings::effects(&old, &new).is_empty());

        let mut new = old.clone();
        new.core.external_controller.cors_origins.clear();
        assert!(AppSettings::effects(&old, &new).is_empty());
        new.core.external_controller.enable = true;
        assert_eq!(AppSettings::effects(&old, &new), Effects::RESTART_CORE);
        let old = new.clone();
        new.core.external_controller.secret = "x".into();
        assert_eq!(AppSettings::effects(&old, &new), Effects::RESTART_CORE);
    }

    #[test]
    fn defaults_round_trip() {
        let text = serde_yaml_ng::to_string(&AppSettings::default()).unwrap();
        let back: AppSettings = serde_yaml_ng::from_str(&text).unwrap();
        assert_eq!(back, AppSettings::default());
        assert!(text.contains("pac-content:"));
        assert!(text.contains("close-behavior: to-tray"));
    }

    #[test]
    fn invalid_values_fall_back_per_field() {
        let text = r#"
general:
  theme: purple
  silent-start: true
system-proxy: 42
ui:
  menu: [home, not-a-page, settings]
future-group:
  x: 1
"#;
        let s: AppSettings = serde_yaml_ng::from_str(text).unwrap();
        assert_eq!(s.general.theme, Theme::System);
        assert!(s.general.silent_start, "other fields of the group survive");
        assert_eq!(s.system_proxy, SysProxySettings::default());
        assert_eq!(s.ui.menu, [Page::Home, Page::Settings]);
        assert!(s.unknown.contains_key("future-group"));
        let out = serde_yaml_ng::to_string(&s).unwrap();
        assert!(out.contains("future-group"));
    }

    #[test]
    fn validation() {
        let mut s = AppSettings::default();
        assert!(s.validate().is_ok());
        s.core.external_controller.enable = true;
        s.core.external_controller.listen = "127.0.0.1".into();
        assert!(s.validate().is_err());
        s.core.external_controller.listen = ":9090".into();
        assert!(s.validate().is_ok());
        assert_eq!(parse_listen("[::1]:9090").unwrap(), ("::1", 9090));
        assert!(parse_listen("x:0").is_err());
    }

    #[test]
    fn secrets_are_random() {
        let a = generate_secret();
        assert_eq!(a.len(), 43);
        assert_ne!(a, generate_secret());
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }
}
