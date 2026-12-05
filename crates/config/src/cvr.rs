//! 从 Clash Verge Rev 的数据目录导入（docs/04-config.md §8.2）。
//!
//! 这里只读取 CVR 的文件并算出导入计划，不写任何文件，也绝不修改 CVR 的目录；
//! 备份、落盘和生效由 cm-core 完成。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_yaml_ng::{Mapping, Value};

use crate::base::{CONTROLLER_KEYS, LINUX_ONLY_PORTS};
use crate::profile::{GLOBAL_MERGE, SEQ_TEMPLATE, default_file_name};
use crate::settings::{
    CoreChannel, HomeCard, HotkeySettings, LogLevel, Page, PortSwitches, TestSite, Theme, TrayClickAction,
    TrayProxyGroups, generate_secret, parse_listen,
};
use crate::subscription::MAX_BODY_BYTES;
use crate::yaml::{mapping_mut, parse_mapping, str_of};
use crate::{AppSettings, ClashBase, ConfigError, DnsConfig, ProfileItem, ProfileKind, Profiles, Result, Uid};

/// CVR 数据目录的名字（Tauri 的 identifier）
pub const CVR_DIR_NAME: &str = "io.github.clash-verge-rev.clash-verge-rev";

/// CVR 默认的控制器密钥，不导入
const PLACEHOLDER_SECRET: &str = "set-your-secret";

/// CVR 快捷键的函数名 → 本应用的动作名
const HOTKEY_ACTIONS: &[(&str, &str)] = &[
    ("open_or_close_dashboard", "toggle-window"),
    ("clash_mode_rule", "mode-rule"),
    ("clash_mode_global", "mode-global"),
    ("clash_mode_direct", "mode-direct"),
    ("toggle_system_proxy", "toggle-system-proxy"),
    ("toggle_tun_mode", "toggle-tun"),
    ("entry_lightweight_mode", "close-main-window"),
    ("reactivate_profiles", "reload-config"),
    ("quit", "quit"),
];

/// clash-base 的端口键 → verge.yaml 中对应的键（config.yaml 中没有时使用）
const PORT_KEYS: [(&str, &str); 5] = [
    ("mixed-port", "verge_mixed_port"),
    ("socks-port", "verge_socks_port"),
    ("port", "verge_port"),
    ("redir-port", "verge_redir_port"),
    ("tproxy-port", "verge_tproxy_port"),
];

/// 由 CVR 的 `theme_setting` 生成的主题文件，放在 themes 目录中，再次导入时覆盖
pub const THEME_FILE: &str = "clash-verge-rev.json";
const THEME_NAMES: [&str; 2] = ["Clash Verge Rev Light", "Clash Verge Rev Dark"];

/// `theme_setting` 中的颜色 → GPUI Kit 主题的颜色、深色主题是否也用。
/// CVR 的文字颜色是配浅色背景的，只放进浅色主题
const THEME_COLORS: [(&str, &str, bool); 6] = [
    ("primary_text", "foreground", false),
    ("secondary_text", "muted.foreground", false),
    ("info_color", "info.background", true),
    ("error_color", "danger.background", true),
    ("warning_color", "warning.background", true),
    ("success_color", "success.background", true),
];

/// CSS 的通用字体族和关键字，不是具体的字体
const GENERIC_FONTS: [&str; 18] = [
    "serif",
    "sans-serif",
    "monospace",
    "cursive",
    "fantasy",
    "system-ui",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
    "emoji",
    "math",
    "fangsong",
    "inherit",
    "initial",
    "unset",
    "-apple-system",
    "blinkmacsystemfont",
];

/// 旧版 Merge 中的序列键，已被 Rules / Proxies / Groups 增强项取代
const LEGACY_KEYS: [(&str, &str, ProfileKind); 3] = [
    ("prepend-rules", "append-rules", ProfileKind::Rules),
    ("prepend-proxies", "append-proxies", ProfileKind::Proxies),
    ("prepend-proxy-groups", "append-proxy-groups", ProfileKind::Groups),
];

pub fn default_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join(CVR_DIR_NAME))
}

/// 目录中有 CVR 的设置或订阅索引
pub fn looks_like_cvr(dir: &Path) -> bool {
    dir.join("verge.yaml").is_file() || dir.join("profiles.yaml").is_file()
}

/// 导入时需要用户注意的事项
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    /// profiles.yaml 中列出的订阅或增强项没有读到文件
    ProfileFile {
        name: String,
        /// 读取出错；`None` 表示文件不存在
        error: Option<String>,
        outcome: FileOutcome,
    },
    /// CVR 的配置文件无法读取，整个跳过
    UnreadableFile {
        file: String,
        error: String,
    },
    /// CVR 的配置文件无法解析，整个跳过
    Unparsable {
        file: String,
        error: String,
    },
    /// 订阅 Merge 中旧式的 prepend- / append- 键已转成序列增强项
    LegacyKeysConverted {
        name: String,
    },
    /// 全局 Merge 中的旧式键没有对应的增强项，原样保留
    LegacyKeysInGlobal,
    /// 文件名被本应用的其他项占用，没有导入
    FileNameConflict {
        name: String,
    },
    /// CVR 的端口正被占用，保留本应用原来的端口
    PortKept {
        key: String,
        port: u16,
        kept: u16,
    },
    /// 导入后的端口仍被占用，通常是 CVR 还在运行
    PortBusy {
        key: String,
        port: u16,
    },
    /// CVR 的控制器地址正被占用，保留本应用原来的地址
    ControllerKept {
        listen: String,
    },
    /// 系统代理、TUN、开机自启的开关不导入
    SwitchesSkipped,
    /// WebDAV 与自动备份暂不支持导入
    BackupSkipped,
    UnknownLanguage(String),
    /// 无法识别的快捷键条目，原样给出
    UnknownHotkey(String),
    /// dns_config.yaml 的 hosts 不是映射
    HostsInvalid,
    // 以下由 cm-core 在执行导入时加入
    /// 导入前的数据已备份到这个目录
    BackedUp(PathBuf),
    /// 切换到 CVR 的当前订阅失败
    ActivateFailed(String),
    /// 这一部分没有导入
    Failed {
        part: Part,
        error: String,
    },
}

/// 没有读到文件的项如何处理
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOutcome {
    /// 本应用已有同一项，保留原样
    Kept,
    /// 增强项导入为空白模板
    Empty,
    /// 远程订阅只导入条目，更新后才能使用
    NeedsUpdate,
    /// 本地订阅没有导入
    Skipped,
}

/// 导入时分开生效的部分，一部分失败不影响其他部分
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Profiles,
    Dns,
    Base,
    /// 内核与外部控制器之外的设置
    Settings,
    /// 内核渠道、入站开关、外部控制器：可能需要重启内核
    Core,
    /// 全局快捷键可能被其他程序占用
    Hotkeys,
    Icons,
    /// 由 `theme_setting` 生成的主题文件
    Theme,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// 导入的订阅名称
    pub profiles: Vec<String>,
    /// 导入的增强项数量
    pub enhancements: usize,
    /// 与 CVR 中 uid 相同、被替换的项
    pub replaced: Vec<String>,
    /// 导入的设置项数量
    pub settings: usize,
    /// 导入了 config.yaml
    pub base: bool,
    /// 导入了 dns_config.yaml
    pub dns: bool,
    /// verge.yaml 中没有对应设置的键
    pub ignored: Vec<String>,
    pub notes: Vec<Note>,
}

/// 从 CVR 目录读出的原始内容
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub dir: PathBuf,
    /// verge.yaml；不存在时为空
    pub verge: Mapping,
    /// config.yaml
    pub config: Option<Mapping>,
    /// dns_config.yaml
    pub dns: Option<Mapping>,
    pub profiles: Option<Profiles>,
    /// 读到的订阅与增强项文件，按 uid
    pub files: HashMap<Uid, String>,
    /// 读取出错的订阅与增强项文件：uid → 错误；文件不存在的不在这里
    pub unreadable: HashMap<Uid, String>,
    /// 读取时发现的问题
    pub notes: Vec<Note>,
}

/// 读取 CVR 目录。单个文件读不出来只记一条 note，只有目录不像 CVR 的数据目录时才报错。
pub fn read(dir: &Path) -> Result<Source> {
    if !looks_like_cvr(dir) {
        return Err(ConfigError::Invalid(format!("{} is not a Clash Verge Rev data directory", dir.display())));
    }
    let mut source = Source { dir: dir.to_owned(), ..Default::default() };
    source.verge = source.mapping("verge.yaml").unwrap_or_default();
    source.config = source.mapping("config.yaml");
    source.dns = source.mapping("dns_config.yaml");

    let Some(text) = source.text("profiles.yaml") else { return Ok(source) };
    let mut profiles = match serde_yaml_ng::from_str::<Profiles>(strip_bom(&text)) {
        Ok(profiles) => profiles,
        Err(e) => {
            source.notes.push(Note::Unparsable { file: "profiles.yaml".into(), error: e.to_string() });
            return Ok(source);
        }
    };
    // 去掉重复的 uid，把不安全的文件名换成默认名，避免读到 profiles 目录之外
    profiles.normalize();
    let profiles_dir = dir.join("profiles");
    for item in &profiles.items {
        match read_text(&profiles_dir.join(&item.file)) {
            Ok(Some(text)) => {
                source.files.insert(item.uid.clone(), text);
            }
            // 是否导入由 plan 决定，note 也在那里加
            Ok(None) => {}
            Err(e) => {
                source.unreadable.insert(item.uid.clone(), e.to_string());
            }
        }
    }
    source.profiles = Some(profiles);
    Ok(source)
}

impl Source {
    fn text(&mut self, file: &str) -> Option<String> {
        match read_text(&self.dir.join(file)) {
            Ok(text) => text,
            Err(e) => {
                self.notes.push(Note::UnreadableFile { file: file.into(), error: e.to_string() });
                None
            }
        }
    }

    fn mapping(&mut self, file: &str) -> Option<Mapping> {
        let text = self.text(file)?;
        parse_mapping(&text)
            .inspect_err(|e| self.notes.push(Note::Unparsable { file: file.into(), error: e.to_string() }))
            .ok()
    }
}

/// 读取文本文件，不存在时返回 None。超过订阅大小上限或不是 UTF-8 时报错。
fn read_text(path: &Path) -> io::Result<Option<String>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > MAX_BODY_BYTES as u64 {
        return Err(io::Error::other(format!("the file is larger than {} MiB", MAX_BODY_BYTES >> 20)));
    }
    let bytes = std::fs::read(path)?;
    String::from_utf8(bytes).map(Some).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not valid UTF-8"))
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn display_name(item: &ProfileItem) -> String {
    if item.name.trim().is_empty() { item.uid.to_string() } else { item.name.clone() }
}

/// 本应用当前的数据
#[derive(Clone, Copy)]
pub struct Current<'a> {
    pub settings: &'a AppSettings,
    pub base: &'a ClashBase,
    pub dns: &'a DnsConfig,
    pub profiles: &'a Profiles,
}

/// 导入计划：`None` 表示这部分不改
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// 快捷键之外的设置；快捷键注册可能因为被其他程序占用而失败，单独放在 `hotkeys`
    pub settings: Option<AppSettings>,
    pub hotkeys: Option<HotkeySettings>,
    /// 要写入 themes 目录 [`THEME_FILE`] 的内容；`settings` 中选了其中的主题
    pub theme: Option<String>,
    pub base: Option<ClashBase>,
    pub dns: Option<DnsConfig>,
    pub profiles: Option<ProfilesPlan>,
    pub report: Report,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfilesPlan {
    /// CVR 中的项，文件名已处理好；与本应用 uid 相同的项替换原项
    pub items: Vec<ProfileItem>,
    /// 要写入 profiles 目录的文件：文件名、内容
    pub files: Vec<(String, String)>,
    /// CVR 的当前订阅
    pub current: Option<Uid>,
}

impl ProfilesPlan {
    pub fn merge_into(&self, profiles: &mut Profiles) {
        for item in &self.items {
            match profiles.find_mut(&item.uid) {
                Some(slot) => *slot = item.clone(),
                None => profiles.items.push(item.clone()),
            }
        }
    }
}

/// 算出导入计划。
///
/// - `port_free`：端口可以使用，即空闲或者正被本应用的内核占用；
/// - `hotkey`：把 CVR 的按键写法规范化成本应用的写法，无法识别时返回 None。
pub fn plan(
    source: &Source,
    current: Current<'_>,
    port_free: &dyn Fn(u16) -> bool,
    hotkey: &dyn Fn(&str) -> Option<String>,
) -> Plan {
    let mut report = Report { notes: source.notes.clone(), ..Default::default() };
    let (settings, hotkeys, theme) = plan_settings(source, current.settings, port_free, hotkey, &mut report);
    let switches = &settings.as_ref().unwrap_or(current.settings).core.ports;
    let base = plan_base(source, current.base, switches, port_free, &mut report);
    let dns = plan_dns(source, current.dns, &mut report);
    let profiles = plan_profiles(source, current.profiles, &mut report);
    report.base = base.is_some();
    report.dns = dns.is_some();
    Plan { settings, hotkeys, theme, base, dns, profiles, report }
}

// ---------------------------------------------------------------------------
// verge.yaml

/// 记录读过的键，剩下的就是没有对应设置的键
struct Verge<'a> {
    map: &'a Mapping,
    used: RefCell<HashSet<&'static str>>,
    applied: Cell<usize>,
}

impl<'a> Verge<'a> {
    fn new(map: &'a Mapping) -> Self {
        Self { map, used: RefCell::default(), applied: Cell::new(0) }
    }

    /// null 视为没有设置
    fn get(&self, key: &'static str) -> Option<&'a Value> {
        self.used.borrow_mut().insert(key);
        self.map.get(key).filter(|v| !v.is_null())
    }

    fn bool(&self, key: &'static str) -> Option<bool> {
        self.get(key)?.as_bool()
    }

    /// 非空白的字符串
    fn str(&self, key: &'static str) -> Option<&'a str> {
        self.get(key)?.as_str().filter(|s| !s.trim().is_empty())
    }

    fn positive(&self, key: &'static str) -> Option<u32> {
        self.get(key)?.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
    }

    fn parse<T: DeserializeOwned>(&self, key: &'static str) -> Option<T> {
        serde_yaml_ng::from_value(self.get(key)?.clone()).ok()
    }

    fn set<T>(&self, slot: &mut T, value: Option<T>) {
        if let Some(value) = value {
            *slot = value;
            self.count();
        }
    }

    fn count(&self) {
        self.applied.set(self.applied.get() + 1);
    }

    /// 有意不导入、由 note 说明或者已不需要的键
    fn skip(&self, keys: &[&'static str]) {
        self.used.borrow_mut().extend(keys);
    }

    fn ignored(&self) -> Vec<String> {
        let used = self.used.borrow();
        let mut keys: Vec<String> = self
            .map
            .iter()
            .filter(|(_, v)| !v.is_null())
            .filter_map(|(k, _)| k.as_str())
            .filter(|k| !used.contains(k))
            .map(str::to_owned)
            .collect();
        keys.sort();
        keys
    }
}

fn plan_settings(
    source: &Source,
    current: &AppSettings,
    port_free: &dyn Fn(u16) -> bool,
    hotkey: &dyn Fn(&str) -> Option<String>,
    report: &mut Report,
) -> (Option<AppSettings>, Option<HotkeySettings>, Option<String>) {
    if source.verge.is_empty() {
        return (None, None, None);
    }
    let v = Verge::new(&source.verge);
    let mut s = current.clone();
    let notes = &mut report.notes;

    // 常规
    if let Some(language) = v.str("language") {
        match language {
            "zh" => v.set(&mut s.general.language, Some(Some("zh-CN".into()))),
            "en" => v.set(&mut s.general.language, Some(Some("en".into()))),
            other => notes.push(Note::UnknownLanguage(other.into())),
        }
    }
    v.set(&mut s.general.theme, v.parse::<Theme>("theme_mode"));
    v.set(&mut s.general.start_page, v.str("start_page").and_then(page));
    v.set(&mut s.general.silent_start, v.bool("enable_silent_start"));
    v.set(&mut s.general.auto_check_update, v.bool("auto_check_update"));
    v.set(&mut s.general.env_type, v.parse("env_type"));

    // 开关类的状态与当前环境有关，导入后由用户自己打开
    let switches: Vec<Option<bool>> =
        ["enable_system_proxy", "enable_tun_mode", "enable_auto_launch"].into_iter().map(|k| v.bool(k)).collect();
    if switches.contains(&Some(true)) {
        notes.push(Note::SwitchesSkipped);
    }

    // 系统代理
    v.set(&mut s.system_proxy.guard, v.bool("enable_proxy_guard"));
    v.set(&mut s.system_proxy.guard_interval, v.positive("proxy_guard_duration"));
    v.set(&mut s.system_proxy.host, v.str("proxy_host").map(|h| h.trim().to_owned()));
    v.set(&mut s.system_proxy.bypass, v.str("system_proxy_bypass").map(split_bypass));
    v.set(&mut s.system_proxy.use_default_bypass, v.bool("use_default_bypass"));
    v.set(&mut s.system_proxy.pac, v.bool("proxy_auto_config"));
    v.set(&mut s.system_proxy.pac_content, v.str("pac_file_content").map(str::to_owned));

    // 内核
    v.set(
        &mut s.core.channel,
        v.str("clash_core").and_then(|core| match core {
            "verge-mihomo" => Some(CoreChannel::Stable),
            "verge-mihomo-alpha" => Some(CoreChannel::Alpha),
            _ => None,
        }),
    );
    v.set(&mut s.core.ports.socks, v.bool("verge_socks_enabled"));
    v.set(&mut s.core.ports.http, v.bool("verge_http_enabled"));
    v.set(&mut s.core.ports.redir, v.bool("verge_redir_enabled"));
    v.set(&mut s.core.ports.tproxy, v.bool("verge_tproxy_enabled"));
    // 端口号在 plan_base 中处理
    v.skip(&PORT_KEYS.map(|(_, verge)| verge));
    v.set(&mut s.core.web_ui_list, v.get("web_ui_list").and_then(strings).filter(|list| !list.is_empty()));
    if v.bool("enable_external_controller") == Some(true) {
        v.count();
        controller(source.config.as_ref(), &mut s, port_free, notes);
    }

    // DNS
    let enable_dns = v.bool("enable_dns_settings");
    let mut has_entries = false;
    let mut any_enabled = false;
    if let Some(entries) = v.get("profile_dns_settings").and_then(Value::as_mapping) {
        for (_, entry) in entries {
            let Some(enabled) = entry.as_mapping().and_then(|e| e.get("enabled")).and_then(Value::as_bool) else {
                continue;
            };
            has_entries = true;
            if enabled {
                any_enabled = true;
            }
        }
    }
    // CVR v2.5+ 按订阅记录在 profile_dns_settings 中；关闭时旧字段 enable_dns_settings 可能仍为 true
    let enable_override = match enable_dns {
        Some(true) if has_entries && !any_enabled => Some(false),
        None if any_enabled => Some(true),
        other => other,
    };
    v.set(&mut s.dns.enable_override, enable_override);

    // 延迟测试
    v.set(&mut s.latency.test_url, v.str("default_latency_test").map(|u| u.trim().to_owned()));
    v.set(&mut s.latency.timeout_ms, v.positive("default_latency_timeout"));
    v.set(&mut s.latency.auto_detect, v.bool("enable_auto_delay_detection"));
    v.set(&mut s.latency.auto_detect_interval, v.positive("auto_delay_detection_interval_minutes"));

    // 界面
    v.set(&mut s.ui.sidebar_collapsed, v.bool("collapse_navbar"));
    v.set(
        &mut s.ui.proxy_columns,
        v.get("proxy_layout_column").and_then(Value::as_u64).map(|n| if (1..=6).contains(&n) { n as u8 } else { 0 }),
    );
    v.set(&mut s.ui.group_icons, v.bool("enable_group_icon"));
    v.set(&mut s.ui.traffic_graph, v.bool("traffic_graph"));
    v.set(&mut s.ui.show_memory, v.bool("enable_memory_usage"));
    v.set(&mut s.ui.home_cards, v.get("home_cards").and_then(Value::as_mapping).and_then(home_cards));
    v.set(&mut s.ui.test_sites, v.get("test_list").and_then(Value::as_sequence).and_then(|list| test_sites(list)));
    let mut unused = Vec::new();
    let theme =
        v.get("theme_setting").and_then(Value::as_mapping).and_then(|t| theme_setting(&v, t, &mut s, &mut unused));

    // 托盘
    v.set(
        &mut s.tray.click_action,
        v.str("tray_event").and_then(|event| match event {
            "main_window" => Some(TrayClickAction::ToggleWindow),
            "system_proxy" => Some(TrayClickAction::ToggleSystemProxy),
            "tun_mode" => Some(TrayClickAction::ToggleTun),
            "tray_menu" => Some(TrayClickAction::ShowMenu),
            _ => None,
        }),
    );
    v.set(
        &mut s.tray.proxy_groups,
        v.str("tray_proxy_groups_display_mode").and_then(|mode| match mode {
            "default" => Some(TrayProxyGroups::Submenu),
            "inline" => Some(TrayProxyGroups::Inline),
            "disable" => Some(TrayProxyGroups::Hidden),
            _ => None,
        }),
    );
    let icons: Vec<bool> =
        ["common_tray_icon", "sysproxy_tray_icon", "tun_tray_icon"].into_iter().filter_map(|k| v.bool(k)).collect();
    v.set(&mut s.tray.custom_icons, (!icons.is_empty()).then(|| icons.contains(&true)));

    // 日志
    v.set(
        &mut s.logging.level,
        v.str("app_log_level").and_then(|level| match level {
            "silent" => Some(LogLevel::Error),
            other => serde_yaml_ng::from_value(Value::from(other)).ok(),
        }),
    );
    v.set(&mut s.logging.max_files, v.positive("app_log_max_count"));

    // 行为
    v.set(&mut s.behavior.close_connections_on_switch, v.bool("auto_close_connection"));
    v.set(&mut s.behavior.builtin_enhance, v.bool("enable_builtin_enhanced"));

    // 备份（M5）
    let backup = [
        "webdav_url",
        "webdav_username",
        "webdav_password",
        "enable_auto_backup_schedule",
        "auto_backup_interval_hours",
        "auto_backup_on_change",
    ];
    let configured = backup
        .into_iter()
        .filter(|k| match v.get(k) {
            Some(Value::Bool(on)) => *on,
            Some(Value::String(s)) => !s.trim().is_empty(),
            _ => false,
        })
        .count();
    if configured > 0 {
        notes.push(Note::BackupSkipped);
    }
    // 本应用的窗口模型本身就是轻量模式，失去焦点时也会自动降低刷新频率（docs/06-ui.md §2、§9）
    v.skip(&["enable_auto_light_weight_mode", "auto_light_weight_minutes", "pause_render_traffic_stats_on_blur"]);

    // 快捷键
    let mut hotkeys = None;
    if let Some(enable) = v.bool("enable_global_hotkey") {
        hotkeys.get_or_insert_with(|| current.hotkeys.clone()).enable_global = enable;
        v.count();
    }
    if let Some(list) = v.get("hotkeys").and_then(Value::as_sequence) {
        let target = hotkeys.get_or_insert_with(|| current.hotkeys.clone());
        for entry in list.iter().filter_map(Value::as_str) {
            let parsed = entry.split_once(',').and_then(|(func, key)| {
                let action = HOTKEY_ACTIONS.iter().find(|(f, _)| *f == func.trim())?.1;
                Some((action, hotkey(key.trim())?))
            });
            let Some((action, key)) = parsed else {
                notes.push(Note::UnknownHotkey(entry.to_owned()));
                continue;
            };
            // 同一个按键只能绑定一个动作
            target.bindings.retain(|a, k| a == action || *k != key);
            target.bindings.insert(action.to_owned(), key);
            v.count();
        }
    }

    report.settings = v.applied.get();
    report.ignored = v.ignored();
    report.ignored.extend(unused);
    report.ignored.sort();
    (Some(s), hotkeys, theme)
}

/// `theme_setting`：主色当作强调色，字体取 CSS 字体列表中第一个具体的字体，文字和状态颜色生成
/// 一份自定义主题并选上，返回主题文件的内容。没有对应设置的键和认不出的值记在 `unused`
fn theme_setting(v: &Verge, setting: &Mapping, s: &mut AppSettings, unused: &mut Vec<String>) -> Option<String> {
    let (mut light, mut dark) = (serde_json::Map::new(), serde_json::Map::new());
    for (key, value) in setting {
        let Some(key) = key.as_str() else { continue };
        // CVR 把没设置的项存成空字符串
        let applied = match value {
            Value::Null => continue,
            Value::String(text) if text.trim().is_empty() => continue,
            Value::String(text) => match key {
                "primary_color" => hex_color(text).map(|c| s.general.accent_color = Some(c[..7].to_owned())),
                "font_family" => font_family(text).map(|f| s.general.font_family = Some(f)),
                _ => THEME_COLORS.iter().find(|(k, ..)| *k == key).and_then(|(_, color, both)| {
                    let hex = hex_color(text)?;
                    if *both {
                        dark.insert((*color).into(), hex.clone().into());
                    }
                    light.insert((*color).into(), hex.into());
                    Some(())
                }),
            },
            _ => None,
        };
        match applied {
            Some(()) => v.count(),
            None => unused.push(format!("theme_setting.{key}")),
        }
    }
    if light.is_empty() {
        return None;
    }
    let [light_name, dark_name] = THEME_NAMES;
    let theme = |name: &str, mode: &str, colors: serde_json::Map<_, _>| serde_json::json!({ "name": name, "mode": mode, "colors": colors });
    let mut themes = vec![theme(light_name, "light", light)];
    s.general.light_theme = Some(light_name.into());
    if !dark.is_empty() {
        themes.push(theme(dark_name, "dark", dark));
        s.general.dark_theme = Some(dark_name.into());
    }
    serde_json::to_string_pretty(&serde_json::json!({ "name": "Clash Verge Rev", "themes": themes })).ok()
}

/// `#rgb`、`#rgba`、`#rrggbb`、`#rrggbbaa`，统一写成大写的 `#RRGGBB` 或 `#RRGGBBAA`
fn hex_color(text: &str) -> Option<String> {
    let digits = text.trim().strip_prefix('#').filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let full: String = match digits.len() {
        3 | 4 => digits.chars().flat_map(|c| [c, c]).collect(),
        6 | 8 => digits.to_owned(),
        _ => return None,
    };
    Some(format!("#{}", full.to_ascii_uppercase()))
}

/// CSS 字体列表中第一个具体的字体
fn font_family(css: &str) -> Option<String> {
    css.split(',')
        .map(|family| family.trim().trim_matches(['"', '\'']).trim())
        .find(|family| !family.is_empty() && !GENERIC_FONTS.contains(&family.to_ascii_lowercase().as_str()))
        .map(str::to_owned)
}

fn page(path: &str) -> Option<Page> {
    Some(match path.trim().trim_end_matches('/') {
        "" | "/home" => Page::Home,
        "/proxies" | "/proxy" => Page::Proxies,
        "/profile" | "/profiles" => Page::Profiles,
        "/connections" => Page::Connections,
        "/rules" => Page::Rules,
        "/logs" => Page::Logs,
        "/test" | "/tests" => Page::Tests,
        "/settings" => Page::Settings,
        _ => return None,
    })
}

/// CVR 的绕过列表是一个字符串，用逗号、分号或换行分隔
fn split_bypass(text: &str) -> Vec<String> {
    text.split([',', ';', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// 序列中的非空字符串
fn strings(value: &Value) -> Option<Vec<String>> {
    Some(
        value
            .as_sequence()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// CVR 的主页卡片是“卡片 → 是否显示”的映射，顺序用本应用的
fn home_cards(cards: &Mapping) -> Option<Vec<HomeCard>> {
    let on = |keys: &[&str]| keys.iter().any(|k| cards.get(*k).and_then(Value::as_bool) == Some(true));
    let list: Vec<HomeCard> = [
        (HomeCard::Profile, &["profile"][..]),
        (HomeCard::CurrentProxy, &["proxy"]),
        (HomeCard::Network, &["network"]),
        (HomeCard::TestSites, &["test"]),
        (HomeCard::Traffic, &["traffic"]),
        (HomeCard::IpInfo, &["ip"]),
        (HomeCard::System, &["systeminfo", "clashinfo"]),
    ]
    .into_iter()
    .filter(|(_, keys)| on(keys))
    .map(|(card, _)| card)
    .collect();
    (!list.is_empty()).then_some(list)
}

/// 测试页的网站；CVR 的图标不导入，本应用用首字母头像
fn test_sites(list: &[Value]) -> Option<Vec<TestSite>> {
    let sites: Vec<TestSite> = list
        .iter()
        .filter_map(|item| {
            let item = item.as_mapping()?;
            let name = str_of(item, "name")?.trim();
            let url = str_of(item, "url")?.trim();
            (!name.is_empty() && !url.is_empty()).then(|| TestSite { name: name.into(), url: url.into() })
        })
        .collect();
    (!sites.is_empty()).then_some(sites)
}

/// 外部控制器：地址、secret 取 config.yaml，CORS 来源与本应用的取并集
fn controller(config: Option<&Mapping>, s: &mut AppSettings, port_free: &dyn Fn(u16) -> bool, notes: &mut Vec<Note>) {
    let ec = &mut s.core.external_controller;
    ec.enable = true;
    let listen_free = |listen: &str| parse_listen(listen).is_ok_and(|(_, port)| port_free(port));

    let listen = config.and_then(|c| str_of(c, "external-controller")).map(str::trim);
    if let Some(listen) = listen.filter(|l| parse_listen(l).is_ok() && *l != ec.listen) {
        if listen_free(listen) {
            ec.listen = listen.to_owned();
        } else {
            notes.push(Note::ControllerKept { listen: listen.to_owned() });
        }
    }
    if !listen_free(&ec.listen)
        && let Ok((_, port)) = parse_listen(&ec.listen)
    {
        notes.push(Note::PortBusy { key: "external-controller".into(), port });
    }

    let secret = config.and_then(|c| str_of(c, "secret")).map(str::trim);
    match secret.filter(|s| !s.is_empty() && *s != PLACEHOLDER_SECRET) {
        Some(secret) => ec.secret = secret.to_owned(),
        None if ec.secret.is_empty() => ec.secret = generate_secret(),
        None => {}
    }

    let origins = config
        .and_then(|c| c.get("external-controller-cors"))
        .and_then(Value::as_mapping)
        .and_then(|cors| cors.get("allow-origins"))
        .and_then(strings)
        .unwrap_or_default();
    // 只要网页来源；`*` 和 CVR 自己的 tauri:// 来源不导入
    for origin in origins {
        if (origin.starts_with("https://") || origin.starts_with("http://")) && !ec.cors_origins.contains(&origin) {
            ec.cors_origins.push(origin);
        }
    }
}

// ---------------------------------------------------------------------------
// config.yaml

fn plan_base(
    source: &Source,
    current: &ClashBase,
    switches: &PortSwitches,
    port_free: &dyn Fn(u16) -> bool,
    report: &mut Report,
) -> Option<ClashBase> {
    let config = source.config.as_ref();
    let verge_ports = PORT_KEYS.iter().any(|(_, key)| source.verge.get(*key).is_some_and(Value::is_u64));
    if config.is_none() && !verge_ports {
        return None;
    }
    let mut base = current.0.clone();
    let skipped = |key: &str| {
        CONTROLLER_KEYS.contains(&key)
            || PORT_KEYS.iter().any(|(port, _)| *port == key)
            // DNS 由 dns.yaml 负责；TUN 开关在设置中，参数下面单独合并
            || matches!(key, "dns" | "hosts" | "tun")
    };
    for (key, value) in config.into_iter().flatten() {
        if key.as_str().is_some_and(|k| !skipped(k)) && !value.is_null() {
            base.insert(key.clone(), value.clone());
        }
    }
    if let Some(tun) = config.and_then(|c| c.get("tun")).and_then(Value::as_mapping) {
        let ours = mapping_mut(&mut base, "tun");
        for (key, value) in tun {
            if key.as_str() != Some("enable") && !value.is_null() {
                ours.insert(key.clone(), value.clone());
            }
        }
    }

    for (key, verge_key) in PORT_KEYS {
        if cfg!(windows) && LINUX_ONLY_PORTS.contains(&key) {
            continue;
        }
        let value = config.and_then(|c| c.get(key)).or_else(|| source.verge.get(verge_key));
        let Some(port) = value.and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0) else {
            continue;
        };
        let enabled = match key {
            "mixed-port" => switches.mixed,
            "socks-port" => switches.socks,
            "port" => switches.http,
            "redir-port" => switches.redir,
            _ => switches.tproxy,
        };
        let ours = current.port(key);
        let port = match ours {
            Some(kept) if enabled && kept != port && !port_free(port) => {
                report.notes.push(Note::PortKept { key: key.into(), port, kept });
                kept
            }
            _ => port,
        };
        if enabled && !port_free(port) {
            report.notes.push(Note::PortBusy { key: key.into(), port });
        }
        base.insert(key.into(), port.into());
    }
    Some(ClashBase(base))
}

// ---------------------------------------------------------------------------
// dns_config.yaml

fn plan_dns(source: &Source, current: &DnsConfig, report: &mut Report) -> Option<DnsConfig> {
    let map = source.dns.as_ref()?;
    let mut dns = current.clone();
    if let Some(Value::Mapping(m)) = map.get("dns") {
        dns.dns = m.clone();
    }
    match map.get("hosts") {
        None | Some(Value::Null) => {}
        Some(Value::Mapping(m)) => dns.hosts = m.clone(),
        Some(Value::Sequence(s)) if s.is_empty() => dns.hosts = Mapping::new(),
        Some(_) => report.notes.push(Note::HostsInvalid),
    }
    Some(dns)
}

// ---------------------------------------------------------------------------
// profiles

fn plan_profiles(source: &Source, current: &Profiles, report: &mut Report) -> Option<ProfilesPlan> {
    let cvr = source.profiles.as_ref()?;
    let mut items = cvr.items.clone();
    let mut texts = source.files.clone();
    convert_legacy(&mut items, &mut texts, report);

    // 本应用中不会被替换的项占用的文件名；CVR 中没有读到文件的项不替换本应用的同一项
    let replacing: HashSet<&Uid> = items.iter().filter(|i| texts.contains_key(&i.uid)).map(|i| &i.uid).collect();
    let mut taken: HashMap<String, Uid> =
        current.items.iter().filter(|i| !replacing.contains(&i.uid)).map(|i| (i.file.clone(), i.uid.clone())).collect();

    let mut plan = ProfilesPlan::default();
    for mut item in items {
        let name = display_name(&item);
        let existing = current.find(&item.uid);
        let mut text = texts.remove(&item.uid);
        let mut missing = None;
        if text.is_none() {
            let outcome = if existing.is_some() {
                FileOutcome::Kept
            } else if item.kind.is_enhancement() {
                text = Some(item.kind.template().to_owned());
                FileOutcome::Empty
            } else if item.kind == ProfileKind::Remote {
                FileOutcome::NeedsUpdate
            } else {
                FileOutcome::Skipped
            };
            let error = source.unreadable.get(&item.uid).cloned();
            let note = Note::ProfileFile { name: name.clone(), error, outcome };
            if matches!(outcome, FileOutcome::Kept | FileOutcome::Skipped) {
                report.notes.push(note);
                continue;
            }
            missing = Some(note);
        }
        if taken.get(&item.file).is_some_and(|uid| *uid != item.uid) {
            let file = default_file_name(&item.uid, &item.kind);
            if taken.contains_key(&file) {
                report.notes.push(Note::FileNameConflict { name });
                continue;
            }
            item.file = file;
        }
        report.notes.extend(missing);
        taken.insert(item.file.clone(), item.uid.clone());
        if let Some(text) = text {
            plan.files.push((item.file.clone(), text));
        }
        if existing.is_some() && !item.uid.is_global() {
            report.replaced.push(name.clone());
        }
        if item.kind.is_profile() {
            report.profiles.push(name);
        } else {
            report.enhancements += 1;
        }
        plan.items.push(item);
    }
    plan.current = cvr.current.clone().filter(|uid| plan.items.iter().any(|i| i.uid == *uid && i.kind.is_profile()));
    Some(plan)
}

/// 把订阅 Merge 中旧式的 prepend- / append- 键移到该订阅的 Rules / Proxies / Groups 增强项：
/// prepend 放到最前，append 放到最后；订阅没有对应的增强项时新建。
fn convert_legacy(items: &mut Vec<ProfileItem>, texts: &mut HashMap<Uid, String>, report: &mut Report) {
    let merges: Vec<Uid> = items.iter().filter(|i| i.kind == ProfileKind::Merge).map(|i| i.uid.clone()).collect();
    for merge in merges {
        let Some(mut map) = texts.get(&merge).and_then(|text| parse_mapping(text).ok()) else { continue };
        let mut legacy = Vec::new();
        for (prepend_key, append_key, kind) in &LEGACY_KEYS {
            let prepend = take_seq(&mut map, prepend_key);
            let append = take_seq(&mut map, append_key);
            if prepend.is_some() || append.is_some() {
                legacy.push((kind, prepend.unwrap_or_default(), append.unwrap_or_default()));
            }
        }
        if legacy.is_empty() {
            continue;
        }
        if merge == GLOBAL_MERGE {
            report.notes.push(Note::LegacyKeysInGlobal);
            continue;
        }
        let owners: Vec<usize> = (0..items.len())
            .filter(|n| items[*n].kind.is_profile() && items[*n].option.merge.as_ref() == Some(&merge))
            .collect();
        // 已有的序列增强项解析不了时不动这个 Merge，以免丢内容
        let unreadable = owners.iter().any(|n| {
            legacy.iter().any(|(kind, ..)| {
                let target = items[*n].option.slot(kind).cloned().flatten();
                target.and_then(|uid| texts.get(&uid)).is_some_and(|text| parse_mapping(text).is_err())
            })
        });
        if owners.is_empty() || unreadable {
            continue;
        }

        let mut done = HashSet::new();
        for owner in owners {
            let mut converted = false;
            for (kind, prepend, append) in &legacy {
                if prepend.is_empty() && append.is_empty() {
                    continue;
                }
                let existing = items[owner].option.slot(kind).cloned().flatten().filter(|uid| texts.contains_key(uid));
                let target = match existing {
                    Some(uid) => uid,
                    None => {
                        let item =
                            ProfileItem::new((*kind).clone(), format!("{} ({})", items[owner].name, kind.as_str()));
                        *items[owner].option.slot_mut(kind).expect("sequence kinds have a slot") =
                            Some(item.uid.clone());
                        texts.insert(item.uid.clone(), SEQ_TEMPLATE.to_owned());
                        let uid = item.uid.clone();
                        items.retain(|i| i.uid != uid);
                        items.push(item);
                        uid
                    }
                };
                converted = true;
                // 几个订阅共用同一个序列增强项时只加一次
                if !done.insert(target.clone()) {
                    continue;
                }
                let mut seq = texts.get(&target).and_then(|text| parse_mapping(text).ok()).unwrap_or_default();
                seq_mut(&mut seq, "prepend").splice(0..0, prepend.iter().cloned());
                seq_mut(&mut seq, "append").extend(append.iter().cloned());
                texts.insert(target, to_yaml(&seq));
            }
            if converted {
                report.notes.push(Note::LegacyKeysConverted { name: display_name(&items[owner]) });
            }
        }
        texts.insert(merge, to_yaml(&map));
    }
}

/// 取出序列键；值不是序列时也删掉
fn take_seq(map: &mut Mapping, key: &str) -> Option<Vec<Value>> {
    match map.shift_remove(key)? {
        Value::Sequence(seq) => Some(seq),
        _ => Some(Vec::new()),
    }
}

fn seq_mut<'a>(map: &'a mut Mapping, key: &str) -> &'a mut Vec<Value> {
    let slot = map.entry(key.into()).or_insert(Value::Sequence(Vec::new()));
    if !slot.is_sequence() {
        *slot = Value::Sequence(Vec::new());
    }
    match slot {
        Value::Sequence(seq) => seq,
        _ => unreachable!(),
    }
}

fn to_yaml(map: &Mapping) -> String {
    if map.is_empty() { String::new() } else { serde_yaml_ng::to_string(map).unwrap_or_default() }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::store::Persist;

    fn yaml(text: &str) -> Mapping {
        parse_mapping(text).unwrap()
    }

    fn defaults() -> (AppSettings, ClashBase, DnsConfig, Profiles) {
        let mut profiles = Profiles::default();
        profiles.ensure_globals();
        (AppSettings::default(), ClashBase::default(), DnsConfig::default(), profiles)
    }

    /// 端口都空闲；按键原样大写
    fn run(source: &Source) -> Plan {
        run_with(source, &|_| true)
    }

    fn run_with(source: &Source, port_free: &dyn Fn(u16) -> bool) -> Plan {
        let (settings, base, dns, profiles) = defaults();
        let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &profiles };
        plan(source, current, port_free, &|key| (!key.is_empty()).then(|| key.to_ascii_uppercase()))
    }

    #[test]
    fn rejects_other_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(dir.path()).is_err());
        assert!(default_dir().is_none_or(|d| d.ends_with(CVR_DIR_NAME)));
    }

    #[test]
    fn reads_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("profiles")).unwrap();
        fs::write(root.join("verge.yaml"), "\u{feff}language: en\n").unwrap();
        fs::write(root.join("config.yaml"), "mixed-port: [").unwrap();
        fs::write(
            root.join("profiles.yaml"),
            r#"
current: Lsample00001
items:
  - { uid: Lsample00001, type: local, name: Sample, file: Lsample00001.yaml }
  - { uid: Lsample00002, type: local, name: Gone, file: Lsample00002.yaml }
  - { uid: Lsample00003, type: local, name: Escape, file: ../verge.yaml }
  - { uid: Lsample00004, type: local, name: Binary, file: Lsample00004.yaml }
"#,
        )
        .unwrap();
        fs::write(root.join("profiles/Lsample00001.yaml"), "proxies: []\n").unwrap();
        fs::write(root.join("profiles/Lsample00004.yaml"), [0xff, 0xfe, 0x00]).unwrap();

        let source = read(root).unwrap();
        assert_eq!(source.verge.get("language").and_then(Value::as_str), Some("en"));
        assert!(source.config.is_none() && source.dns.is_none());
        assert_eq!(source.files.len(), 1);
        assert_eq!(source.files.get("Lsample00001").map(String::as_str), Some("proxies: []\n"));
        let profiles = source.profiles.as_ref().unwrap();
        assert_eq!(profiles.find("Lsample00003").unwrap().file, "Lsample00003.yaml", "unsafe name replaced");

        assert!(matches!(&source.notes[..], [Note::Unparsable { file, .. }] if file == "config.yaml"));
        assert_eq!(source.unreadable.keys().collect::<Vec<_>>(), ["Lsample00004"]);
    }

    #[test]
    fn maps_settings() {
        let source = Source {
            verge: yaml(
                r#"
language: zh
theme_mode: dark
start_page: /profile
enable_silent_start: true
env_type: fish
enable_system_proxy: true
enable_tun_mode: false
proxy_guard_duration: 0
proxy_host: " 127.0.0.2 "
system_proxy_bypass: "a.example; b.example,
  c.example"
use_default_bypass: false
clash_core: verge-mihomo-alpha
verge_socks_enabled: true
verge_mixed_port: 7897
web_ui_list: []
default_latency_timeout: 3000
proxy_layout_column: 9
home_cards: { profile: true, proxy: false, test: true, clashinfo: true }
test_list:
  - { uid: x, name: Example, url: "https://example.com", icon: "<svg/>" }
  - { name: "", url: "https://empty.example" }
tray_event: tray_menu
tray_proxy_groups_display_mode: disable
app_log_level: silent
auto_close_connection: false
webdav_url: https://dav.example
enable_global_hotkey: false
hotkeys:
  - open_or_close_dashboard,ctrl+alt+d
  - clash_mode_rule,ctrl+alt+r
  - launch_rockets,ctrl+alt+x
  - broken
startup_script: /tmp/x.sh
theme_setting: null
menu_icon: monochrome
pause_render_traffic_stats_on_blur: true
"#,
            ),
            ..Default::default()
        };
        let plan = run(&source);
        let s = plan.settings.unwrap();
        assert_eq!(s.general.language.as_deref(), Some("zh-CN"));
        assert_eq!(s.general.theme, Theme::Dark);
        assert_eq!(s.general.start_page, Page::Profiles);
        assert!(s.general.silent_start);
        assert_eq!(s.general.env_type, crate::settings::EnvType::Fish);
        assert!(!s.system_proxy.enable, "switches are not imported");
        assert_eq!(s.system_proxy.guard_interval, 30, "zero is ignored");
        assert_eq!(s.system_proxy.host, "127.0.0.2");
        assert_eq!(s.system_proxy.bypass, ["a.example", "b.example", "c.example"]);
        assert!(!s.system_proxy.use_default_bypass);
        assert_eq!(s.core.channel, CoreChannel::Alpha);
        assert!(s.core.ports.socks && !s.core.ports.http);
        assert_eq!(s.core.web_ui_list, AppSettings::default().core.web_ui_list, "empty list keeps ours");
        assert_eq!(s.latency.timeout_ms, 3000);
        assert_eq!(s.ui.proxy_columns, 0);
        assert_eq!(s.ui.home_cards, [HomeCard::Profile, HomeCard::TestSites, HomeCard::System]);
        assert_eq!(s.ui.test_sites, [TestSite { name: "Example".into(), url: "https://example.com".into() }]);
        assert_eq!(s.tray.click_action, TrayClickAction::ShowMenu);
        assert_eq!(s.tray.proxy_groups, TrayProxyGroups::Hidden);
        assert_eq!(s.logging.level, LogLevel::Error);
        assert!(!s.behavior.close_connections_on_switch);
        assert_eq!(s.hotkeys, HotkeySettings::default(), "hotkeys are applied separately");
        assert!(plan.theme.is_none() && s.general.light_theme.is_none());
        assert!(s.validate().is_ok());

        let hotkeys = plan.hotkeys.unwrap();
        assert!(!hotkeys.enable_global);
        assert_eq!(hotkeys.bindings.get("toggle-window").map(String::as_str), Some("CTRL+ALT+D"));
        assert_eq!(hotkeys.bindings.get("mode-rule").map(String::as_str), Some("CTRL+ALT+R"));
        assert_eq!(hotkeys.bindings.len(), 2);

        let report = &plan.report;
        assert_eq!(report.ignored, ["menu_icon", "startup_script"]);
        for note in [
            Note::SwitchesSkipped,
            Note::BackupSkipped,
            Note::UnknownHotkey("launch_rockets,ctrl+alt+x".into()),
            Note::UnknownHotkey("broken".into()),
        ] {
            assert!(report.notes.contains(&note), "{note:?}");
        }
        assert!(report.settings >= 20);
        assert!(plan.base.is_some(), "verge ports alone produce a base");
        assert!(plan.dns.is_none() && plan.profiles.is_none());
    }

    #[test]
    fn unknown_language_is_reported() {
        let source = Source { verge: yaml("language: tt\ntheme_mode: purple"), ..Default::default() };
        let plan = run(&source);
        let s = plan.settings.unwrap();
        assert_eq!(s.general.language, None);
        assert_eq!(s.general.theme, Theme::System);
        assert_eq!(plan.report.notes, [Note::UnknownLanguage("tt".into())]);
        assert!(plan.hotkeys.is_none());
    }

    #[test]
    fn converts_theme_setting() {
        let source = Source {
            verge: yaml(
                r##"
theme_setting:
  primary_color: "#0f766e80"
  secondary_color: "#9333ea"
  primary_text: "#1c1917"
  secondary_text: " #78716C "
  info_color: "#08f"
  error_color: rgb(220, 38, 38)
  warning_color: ""
  success_color: "#15803d"
  font_family: "'Sarasa UI SC', system-ui, sans-serif"
  css_injection: "body { color: red }"
  background_opacity: 0.5
"##,
            ),
            ..Default::default()
        };
        let plan = run(&source);
        let s = plan.settings.unwrap();
        assert_eq!(s.general.accent_color.as_deref(), Some("#0F766E"), "accents have no alpha");
        assert_eq!(s.general.font_family.as_deref(), Some("Sarasa UI SC"));
        assert_eq!(s.general.light_theme.as_deref(), Some(THEME_NAMES[0]));
        assert_eq!(s.general.dark_theme.as_deref(), Some(THEME_NAMES[1]));
        assert_eq!(plan.report.settings, 6);
        assert_eq!(
            plan.report.ignored,
            [
                "theme_setting.background_opacity",
                "theme_setting.css_injection",
                "theme_setting.error_color",
                "theme_setting.secondary_color"
            ]
        );

        let file: serde_json::Value = serde_json::from_str(&plan.theme.unwrap()).unwrap();
        let themes = file["themes"].as_array().unwrap();
        assert_eq!(themes.len(), 2);
        assert_eq!((&themes[0]["name"], &themes[0]["mode"]), (&THEME_NAMES[0].into(), &"light".into()));
        assert_eq!(
            themes[0]["colors"],
            serde_json::json!({
                "foreground": "#1C1917",
                "muted.foreground": "#78716C",
                "info.background": "#0088FF",
                "success.background": "#15803D",
            })
        );
        // 文字颜色不放进深色主题
        assert_eq!((&themes[1]["name"], &themes[1]["mode"]), (&THEME_NAMES[1].into(), &"dark".into()));
        assert_eq!(
            themes[1]["colors"],
            serde_json::json!({ "info.background": "#0088FF", "success.background": "#15803D" })
        );
    }

    #[test]
    fn theme_setting_without_colors() {
        // 只有文字颜色时只生成浅色主题；没有颜色时不生成主题
        let verge = yaml("theme_setting: { primary_text: '#111', font_family: 'monospace, \"Fira Sans\"' }");
        let plan = run(&Source { verge, ..Default::default() });
        let s = plan.settings.unwrap();
        assert_eq!(s.general.font_family.as_deref(), Some("Fira Sans"));
        assert_eq!((s.general.light_theme.as_deref(), s.general.dark_theme), (Some(THEME_NAMES[0]), None));
        let file: serde_json::Value = serde_json::from_str(&plan.theme.unwrap()).unwrap();
        assert_eq!(file["themes"].as_array().unwrap().len(), 1);

        let verge = yaml("theme_setting: { primary_color: '#2563eb', font_family: 'sans-serif' }");
        let plan = run(&Source { verge, ..Default::default() });
        let s = plan.settings.unwrap();
        assert_eq!(s.general.accent_color.as_deref(), Some("#2563EB"));
        assert_eq!((s.general.font_family, s.general.light_theme), (None, None));
        assert!(plan.theme.is_none());
        assert_eq!(plan.report.ignored, ["theme_setting.font_family"]);

        for bad in ["#12345", "#ggg", "2563eb", "#"] {
            assert_eq!(hex_color(bad), None, "{bad}");
        }
        assert_eq!(hex_color("#abcd").as_deref(), Some("#AABBCCDD"));
    }

    #[test]
    fn base_and_controller() {
        let source = Source {
            verge: yaml("enable_external_controller: true\nverge_socks_enabled: true"),
            config: Some(yaml(
                r#"
mixed-port: 7897
socks-port: 7000
port: 7001
allow-lan: true
mode: global
external-controller: 127.0.0.1:9090
external-controller-unix: verge.sock
secret: set-your-secret
external-controller-cors:
  allow-origins: ["*", "tauri://localhost", "https://panel.example"]
dns: { enable: true }
tun:
  enable: true
  stack: gvisor
  mtu: null
"#,
            )),
            ..Default::default()
        };
        // 7897 与 9090 被占用（CVR 还在运行）
        let plan = run_with(&source, &|port| !matches!(port, 7897 | 7000 | 9090));
        let base = plan.base.unwrap();
        assert!(base.validate().is_ok());
        for key in CONTROLLER_KEYS {
            assert!(!base.0.contains_key(*key), "{key}");
        }
        assert!(!base.0.contains_key("dns"));
        assert_eq!(base.mode(), "global");
        assert_eq!(base.get("allow-lan"), Some(&Value::Bool(true)));
        assert_eq!(base.port("port"), Some(7001), "disabled ports are imported as is");
        assert_eq!(base.port("mixed-port"), Some(7897));
        assert_eq!(base.port("socks-port"), Some(7898), "busy port keeps ours");
        let tun = base.get("tun").and_then(Value::as_mapping).unwrap();
        assert_eq!(str_of(tun, "stack"), Some("gvisor"));
        assert!(!tun.contains_key("enable"));
        assert_eq!(tun.get("mtu").and_then(Value::as_u64), Some(1500));

        let notes = &plan.report.notes;
        assert!(notes.contains(&Note::PortKept { key: "socks-port".into(), port: 7000, kept: 7898 }));
        assert!(notes.contains(&Note::PortBusy { key: "mixed-port".into(), port: 7897 }));
        assert!(notes.contains(&Note::ControllerKept { listen: "127.0.0.1:9090".into() }));
        assert!(!notes.iter().any(|n| matches!(n, Note::PortBusy { port: 7001, .. })));

        let ec = plan.settings.unwrap().core.external_controller;
        assert!(ec.enable);
        assert_eq!(ec.listen, "127.0.0.1:9097");
        assert_eq!(ec.secret.len(), 43, "placeholder secret replaced by a random one");
        assert!(ec.cors_origins.contains(&"https://panel.example".into()));
        assert!(!ec.cors_origins.iter().any(|o| o == "*" || o.starts_with("tauri")));
    }

    #[test]
    fn controller_address_and_secret() {
        let source = Source {
            verge: yaml("enable_external_controller: true"),
            config: Some(yaml("external-controller: 0.0.0.0:9090\nsecret: s3cret")),
            ..Default::default()
        };
        let ec = run(&source).settings.unwrap().core.external_controller;
        assert_eq!(ec.listen, "0.0.0.0:9090");
        assert_eq!(ec.secret, "s3cret");

        let source = Source { verge: yaml("enable_external_controller: false"), ..source };
        assert!(!run(&source).settings.unwrap().core.external_controller.enable);
    }

    #[test]
    fn dns_and_confirmations() {
        let profile = "proxies: []\ndns:\n  nameserver-policy:\n    geosite:cn: 223.5.5.5\n";
        let source = Source {
            verge: yaml(
                "enable_dns_settings: true\nprofile_dns_settings:\n  Rsample00001: { enabled: true }\n  \
                 Rsample00002: { enabled: false }\n  Rmissing0001: { enabled: true }\n",
            ),
            dns: Some(yaml("dns: { enable: false, ipv6: false }\nhosts: [x]")),
            files: HashMap::from([
                ("Rsample00001".into(), profile.to_owned()),
                ("Rsample00002".into(), profile.to_owned()),
            ]),
            ..Default::default()
        };
        let plan = run(&source);
        let s = plan.settings.unwrap();
        assert!(s.dns.enable_override);
        let dns = plan.dns.unwrap();
        assert_eq!(dns.dns.get("enable"), Some(&Value::Bool(false)));
        assert!(!dns.dns.contains_key("nameserver"), "dns is replaced");
        assert!(dns.hosts.is_empty());
        assert!(plan.report.notes.contains(&Note::HostsInvalid));
        assert!(plan.report.dns);
    }

    #[test]
    fn dns_override_disabled_when_all_profiles_disabled() {
        let profile = "proxies: []\ndns:\n  proxy-server-nameserver: [223.5.5.5]\n";
        let source = Source {
            verge: yaml("enable_dns_settings: true\nprofile_dns_settings:\n  Rsample00001: { enabled: false }\n"),
            files: HashMap::from([("Rsample00001".into(), profile.to_owned())]),
            ..Default::default()
        };
        let s = run(&source).settings.unwrap();
        assert!(!s.dns.enable_override);

        // 旧版 CVR 没有 profile_dns_settings 时，沿用 enable_dns_settings
        let legacy = Source { verge: yaml("enable_dns_settings: true\n"), ..Default::default() };
        assert!(run(&legacy).settings.unwrap().dns.enable_override);

        // 只写了 profile_dns_settings 且有启用的订阅时，也打开总开关
        let per_profile_only = Source {
            verge: yaml("profile_dns_settings:\n  Rsample00001: { enabled: true }\n"),
            files: HashMap::from([("Rsample00001".into(), profile.to_owned())]),
            ..Default::default()
        };
        let s = run(&per_profile_only).settings.unwrap();
        assert!(s.dns.enable_override);
    }

    fn profiles_source(items: &str, files: &[(&str, &str)]) -> Source {
        Source {
            profiles: Some(serde_yaml_ng::from_str(items).unwrap()),
            files: files.iter().map(|(uid, text)| ((*uid).into(), (*text).to_owned())).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn merges_profiles() {
        let source = profiles_source(
            r#"
current: Rsample00001
items:
  - uid: Rsample00001
    type: remote
    name: Remote
    file: Rsample00001.yaml
    url: https://sub.example/x
    option: { merge: msample00001, rules: rsample00001 }
  - { uid: msample00001, type: merge, name: m, file: m.yaml }
  - { uid: rsample00001, type: rules, name: r, file: rsample00001.yaml }
  - { uid: Merge, type: merge, name: Global, file: Merge.yaml }
  - { uid: Lsample00002, type: local, name: Lost, file: Lsample00002.yaml }
  - { uid: Rsample00003, type: remote, name: Later, file: Rsample00003.yaml, url: "https://sub.example/y" }
"#,
            &[
                ("Rsample00001", "proxies: []\n"),
                ("msample00001", "# merge\n"),
                ("Merge", "mode: rule\n"),
                // rsample00001 的文件丢了：增强项用模板补上
            ],
        );
        let mut source = source;
        source.unreadable.insert("Rsample00003".into(), "denied".into());
        let (settings, base, dns, mut ours) = defaults();
        let mut existing = ProfileItem::new(ProfileKind::Local, "Mine");
        existing.file = "m.yaml".into();
        ours.items.push(existing.clone());
        let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &ours };
        let plan = plan(&source, current, &|_| true, &|_| None);
        assert!(plan.settings.is_none() && plan.base.is_none() && plan.dns.is_none());
        let profiles = plan.profiles.unwrap();
        assert_eq!(profiles.current.as_deref(), Some("Rsample00001"));
        assert_eq!(profiles.items.len(), 5);
        assert!(profiles.items.iter().all(|i| i.uid != "Lsample00002"));

        let merge = profiles.items.iter().find(|i| i.uid == "msample00001").unwrap();
        assert_eq!(merge.file, "msample00001.yaml", "renamed: our item uses m.yaml");
        let files: HashMap<&str, &str> = profiles.files.iter().map(|(f, t)| (f.as_str(), t.as_str())).collect();
        assert_eq!(files.get("msample00001.yaml"), Some(&"# merge\n"));
        assert_eq!(files.get("rsample00001.yaml"), Some(&SEQ_TEMPLATE));
        assert!(!files.contains_key("Lsample00002.yaml") && !files.contains_key("Rsample00003.yaml"));

        let report = &plan.report;
        assert_eq!(report.profiles, ["Remote", "Later"]);
        assert_eq!(report.enhancements, 3);
        assert!(report.replaced.is_empty(), "globals are not reported as replaced");
        let missing = |name: &str, error: Option<&str>, outcome| Note::ProfileFile {
            name: name.into(),
            error: error.map(str::to_owned),
            outcome,
        };
        assert_eq!(
            report.notes,
            [
                missing("r", None, FileOutcome::Empty),
                missing("Lost", None, FileOutcome::Skipped),
                missing("Later", Some("denied"), FileOutcome::NeedsUpdate),
            ]
        );

        let mut merged = ours.clone();
        profiles.merge_into(&mut merged);
        merged.current = profiles.current.clone();
        assert!(merged.validate().is_ok());
        assert_eq!(merged.items.len(), ours.items.len() + 4);
        assert_eq!(merged.find(GLOBAL_MERGE).unwrap().name, "Global");
    }

    #[test]
    fn file_name_conflicts() {
        let source = profiles_source(
            "items:\n  - { uid: Lsample00001, type: local, name: A, file: shared.yaml }\n  \
             - { uid: Lsample00002, type: local, name: B, file: shared.yaml }\n",
            &[("Lsample00001", "a"), ("Lsample00002", "b")],
        );
        let (settings, base, dns, mut ours) = defaults();
        let mut mine = ProfileItem::new(ProfileKind::Local, "Mine");
        mine.file = "shared.yaml".into();
        let mut squatter = ProfileItem::new(ProfileKind::Local, "Squatter");
        squatter.file = "Lsample00002.yaml".into();
        ours.items.extend([mine, squatter]);
        let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &ours };
        let plan = plan(&source, current, &|_| true, &|_| None);
        let profiles = plan.profiles.unwrap();
        assert_eq!(profiles.items.len(), 1);
        assert_eq!(profiles.items[0].file, "Lsample00001.yaml");
        assert_eq!(profiles.files, [("Lsample00001.yaml".to_owned(), "a".to_owned())]);
        assert_eq!(plan.report.notes, [Note::FileNameConflict { name: "B".into() }]);
    }

    #[test]
    fn replaces_same_uid() {
        let source = profiles_source(
            "items:\n  - { uid: Lsample00001, type: local, name: New, file: Lsample00001.yaml }\n  \
             - { uid: Lsample00002, type: local, name: Missing, file: Lsample00002.yaml }\n  \
             - { uid: Lsample00003, type: local, name: Other, file: Lsample00002.yaml }\n",
            &[("Lsample00001", "new"), ("Lsample00003", "other")],
        );
        let (settings, base, dns, mut ours) = defaults();
        for (uid, name) in [("Lsample00001", "Old"), ("Lsample00002", "Kept")] {
            let mut item = ProfileItem::new(ProfileKind::Local, name);
            item.uid = uid.into();
            item.file = format!("{uid}.yaml");
            ours.items.push(item);
        }
        let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &ours };
        let plan = plan(&source, current, &|_| true, &|_| None);
        assert_eq!(plan.report.replaced, ["New"]);
        assert_eq!(
            plan.report.notes,
            [Note::ProfileFile { name: "Missing".into(), error: None, outcome: FileOutcome::Kept }]
        );
        let profiles = plan.profiles.unwrap();
        let other = profiles.items.iter().find(|i| i.uid == "Lsample00003").unwrap();
        assert_eq!(other.file, "Lsample00003.yaml", "ours keeps its file");
        let mut merged = ours.clone();
        profiles.merge_into(&mut merged);
        assert_eq!(merged.items.len(), ours.items.len() + 1);
        assert_eq!(merged.find("Lsample00001").unwrap().name, "New");
        assert_eq!(merged.find("Lsample00002").unwrap().name, "Kept", "missing file keeps ours");
    }

    #[test]
    fn converts_legacy_merge_keys() {
        let source = profiles_source(
            r#"
items:
  - { uid: Lsample00001, type: local, name: A, file: a.yaml, option: { merge: msample00001, rules: rsample00001 } }
  - { uid: Lsample00002, type: local, name: B, file: b.yaml, option: { merge: msample00001 } }
  - { uid: msample00001, type: merge, file: m.yaml }
  - { uid: rsample00001, type: rules, file: r.yaml }
  - { uid: Merge, type: merge, file: Merge.yaml }
"#,
            &[
                ("Lsample00001", "rules: []"),
                ("Lsample00002", "rules: []"),
                (
                    "msample00001",
                    "mode: rule\nprepend-rules: [\"DOMAIN,a.example,DIRECT\"]\nappend-rules: [\"MATCH,DIRECT\"]\n\
                     append-proxies: null\n",
                ),
                ("rsample00001", "prepend: [\"DOMAIN,old.example,DIRECT\"]\nappend: []\ndelete: []\n"),
                ("Merge", "prepend-proxies: []\n"),
            ],
        );
        let plan = run(&source);
        let profiles = plan.profiles.unwrap();
        let text = |uid: &str| {
            let item = profiles.items.iter().find(|i| i.uid == uid).unwrap();
            let (_, text) = profiles.files.iter().find(|(f, _)| *f == item.file).unwrap();
            yaml(text)
        };
        let strs = |map: &Mapping, key: &str| -> Vec<String> { strings(map.get(key).unwrap()).unwrap() };

        let merge = text("msample00001");
        assert_eq!(merge.len(), 1, "legacy keys removed: {merge:?}");
        let rules = text("rsample00001");
        assert_eq!(strs(&rules, "prepend"), ["DOMAIN,a.example,DIRECT", "DOMAIN,old.example,DIRECT"]);
        assert_eq!(strs(&rules, "append"), ["MATCH,DIRECT"]);

        // B 没有 Rules 增强项：新建一个
        let b = profiles.items.iter().find(|i| i.uid == "Lsample00002").unwrap();
        let created = b.option.rules.clone().unwrap();
        let item = profiles.items.iter().find(|i| i.uid == created).unwrap();
        assert_eq!(item.kind, ProfileKind::Rules);
        assert_eq!(item.name, "B (rules)");
        assert_eq!(strs(&text(&created), "prepend"), ["DOMAIN,a.example,DIRECT"]);
        assert!(b.option.proxies.is_none(), "empty legacy lists create nothing");

        assert_eq!(text(GLOBAL_MERGE).len(), 1, "global merge is left alone");
        let notes = &plan.report.notes;
        assert!(notes.contains(&Note::LegacyKeysConverted { name: "A".into() }));
        assert!(notes.contains(&Note::LegacyKeysConverted { name: "B".into() }));
        assert!(notes.contains(&Note::LegacyKeysInGlobal));
    }
}
