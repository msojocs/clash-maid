//! 快捷键（docs/07-platform.md §4）。
//!
//! Windows 和 X11 下注册为系统热键；Wayland 下或关闭全局快捷键时，绑定只在窗口有焦点时生效，由按键拦截器处理。
//! 录入按键也走拦截器，录入期间注销系统热键，否则按下已绑定的组合会被系统热键截走。

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use cg_config::settings::HotkeySettings;
use cg_config::{AppSettings, Effects};
use cg_core::settings::{EffectHandler, Timing};
use cg_core::{CoreError, ErrorKind};
use futures::future::BoxFuture;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui_kit::{App, Global, InputPreference, Keystroke, KeystrokeEvent, Modifiers, Window};
use rust_i18n::t;
use tokio::sync::{oneshot, watch};

use super::notify;
use crate::command::Command;
use crate::models;

/// 可以绑定的命令和显示名的翻译键，按设置页上的顺序
pub const ACTIONS: &[(Command, &str)] = &[
    (Command::ToggleWindow, "command.toggle_window"),
    (Command::CloseMainWindow, "command.close_main_window"),
    (Command::ToggleSystemProxy, "command.toggle_system_proxy"),
    (Command::ToggleTun, "command.toggle_tun"),
    (Command::ModeRule, "command.mode_rule"),
    (Command::ModeGlobal, "command.mode_global"),
    (Command::ModeDirect, "command.mode_direct"),
    (Command::ReloadConfig, "command.reload_config"),
    (Command::RestartCore, "command.restart_core"),
    (Command::UpdateCurrentProfile, "command.update_current_profile"),
    (Command::UpdateAllProfiles, "command.update_all_profiles"),
    (Command::CloseAllConnections, "command.close_all_connections"),
    (Command::CopyProxyEnv, "command.copy_proxy_env"),
    (Command::Quit, "command.quit"),
];

pub fn label(command: Command) -> String {
    match ACTIONS.iter().find(|(c, _)| *c == command) {
        Some((_, key)) => t!(*key).into_owned(),
        None => command.name().to_owned(),
    }
}

/// 美式键盘上按住 Shift 得到的符号 → 键本身
const SHIFTED: &[(&str, &str)] = &[
    ("~", "`"),
    ("!", "1"),
    ("@", "2"),
    ("#", "3"),
    ("$", "4"),
    ("%", "5"),
    ("^", "6"),
    ("&", "7"),
    ("*", "8"),
    ("(", "9"),
    (")", "0"),
    ("_", "-"),
    ("+", "="),
    ("{", "["),
    ("}", "]"),
    ("|", "\\"),
    (":", ";"),
    ("\"", "'"),
    ("<", ","),
    (">", "."),
    ("?", "/"),
];

/// global-hotkey 认识的符号键
const PUNCTUATION: &str = "`-=[]\\;',./";

/// GPUI 的键名 → 保存的键名
const NAMED_KEYS: &[(&str, &str)] = &[
    ("space", "Space"),
    ("enter", "Enter"),
    ("tab", "Tab"),
    ("backspace", "Backspace"),
    ("delete", "Delete"),
    ("insert", "Insert"),
    ("home", "Home"),
    ("end", "End"),
    ("pageup", "PageUp"),
    ("pagedown", "PageDown"),
    ("up", "Up"),
    ("down", "Down"),
    ("left", "Left"),
    ("right", "Right"),
];

/// 一个按键组合，保存成 `Ctrl+Alt+Shift+Super+键` 的形式
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Shortcut {
    ctrl: bool,
    alt: bool,
    shift: bool,
    logo: bool,
    /// 大写字母、数字、符号、`F1`、`PageUp` 等
    key: String,
}

impl Shortcut {
    /// 解析保存的字符串，大小写和修饰键的写法都放宽
    pub fn parse(text: &str) -> Option<Self> {
        let mut shortcut = Self { ctrl: false, alt: false, shift: false, logo: false, key: String::new() };
        for token in text.split('+') {
            let token = token.trim().to_ascii_lowercase();
            match token.as_str() {
                "ctrl" | "control" => shortcut.ctrl = true,
                // Electron / Tauri 的写法（CVR 导入）；macOS 上是 Command，Windows 和 Linux 上是 Ctrl
                "cmdorctrl" | "cmdorcontrol" | "commandorctrl" | "commandorcontrol" => {
                    if cfg!(target_os = "macos") {
                        shortcut.logo = true;
                    } else {
                        shortcut.ctrl = true;
                    }
                }
                "alt" | "option" => shortcut.alt = true,
                "shift" => shortcut.shift = true,
                "super" | "meta" | "win" | "cmd" | "command" => shortcut.logo = true,
                _ if shortcut.key.is_empty() => shortcut.key = key_name(&token)?,
                _ => return None,
            }
        }
        (!shortcut.key.is_empty()).then_some(shortcut)
    }

    /// GPUI 给出的按键。按住 Shift 的符号键报告的是符号本身，这里换回键本身并加上 Shift。
    /// 只按了修饰键或者是不支持的键时返回 None。
    fn from_parts(modifiers: &Modifiers, key: &str) -> Option<Self> {
        let (key, shifted) = match SHIFTED.iter().find(|(symbol, _)| *symbol == key) {
            Some((_, base)) => (*base, true),
            None => (key, false),
        };
        Some(Self {
            ctrl: modifiers.control,
            alt: modifiers.alt,
            shift: modifiers.shift || shifted,
            logo: modifiers.platform,
            key: key_name(key)?,
        })
    }

    pub fn from_keystroke(keystroke: &Keystroke) -> Option<Self> {
        Self::from_parts(&keystroke.modifiers, &keystroke.key)
    }

    /// 至少要有 Ctrl、Alt 或 Super；F13–F24 平时用不到，可以单独使用
    pub fn is_valid(&self) -> bool {
        let high_function = self.key.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| n >= 13);
        self.ctrl || self.alt || self.logo || high_function
    }

    fn hotkey(&self) -> Option<HotKey> {
        self.to_string().parse().ok()
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (on, name) in [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.logo, "Super")] {
            if on {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&self.key)
    }
}

/// 统一成保存的写法，无效时返回 None（从 CVR 导入）
pub fn normalize(text: &str) -> Option<String> {
    Shortcut::parse(text).filter(Shortcut::is_valid).map(|s| s.to_string())
}

fn key_name(key: &str) -> Option<String> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return (c.is_ascii_alphanumeric() || PUNCTUATION.contains(c)).then(|| c.to_ascii_uppercase().to_string());
    }
    let key = key.to_ascii_lowercase();
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=24).contains(n)) {
        return Some(format!("F{n}"));
    }
    NAMED_KEYS.iter().find(|(name, _)| *name == key).map(|(_, name)| (*name).to_owned())
}

/// 系统热键不可用的原因
pub enum Unavailable {
    /// Wayland 不允许普通程序全局抓键
    Wayland,
    Failed(String),
}

/// 绑定没有生效的原因，显示在设置页
pub enum Problem {
    Invalid,
    /// 与另一个命令的绑定相同，只有先出现的生效
    Duplicate(Command),
    /// 被其他程序占用
    InUse,
    Failed(String),
}

impl Problem {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid => t!("settings.hotkeys.problem_invalid").into_owned(),
            Self::Duplicate(command) => t!("settings.hotkeys.problem_duplicate", name = label(*command)).into_owned(),
            Self::InUse => t!("settings.hotkeys.problem_in_use").into_owned(),
            Self::Failed(e) => t!("settings.hotkeys.problem_failed", error = e).into_owned(),
        }
    }
}

struct Registered {
    hotkey: HotKey,
    command: Command,
}

pub struct Hotkeys {
    manager: Result<GlobalHotKeyManager, Unavailable>,
    /// 当前生效的设置
    applied: HotkeySettings,
    /// 已注册的系统热键
    registered: HashMap<Shortcut, Registered>,
    /// 只在窗口有焦点时生效的绑定
    local: HashMap<Shortcut, Command>,
    /// 动作名 → 没有生效的原因
    problems: BTreeMap<String, Problem>,
    /// 正在为这个命令录入按键
    recording: Option<Command>,
}

impl Global for Hotkeys {}

impl Hotkeys {
    pub fn recording(&self) -> Option<Command> {
        self.recording
    }

    pub fn problem(&self, command: Command) -> Option<&Problem> {
        self.problems.get(command.name())
    }

    pub fn unavailable(&self) -> Option<&Unavailable> {
        self.manager.as_ref().err()
    }

    /// 按新设置注册。`strict` 时修改过的绑定注册失败会恢复原来的注册并返回错误，由设置服务回滚这次修改；
    /// 其余失败只记在 `problems` 里
    fn sync(&mut self, settings: &HotkeySettings, strict: bool) -> cg_core::Result<()> {
        let previous = std::mem::replace(&mut self.applied, settings.clone());
        if let Err(e) = self.register(settings, &previous, strict) {
            let _ = self.register(&previous, &previous, false);
            self.applied = previous;
            return Err(e);
        }
        Ok(())
    }

    /// 录入开始或结束后按当前设置重新注册
    fn resync(&mut self) {
        let settings = self.applied.clone();
        let _ = self.register(&settings, &settings, false);
    }

    fn register(&mut self, settings: &HotkeySettings, previous: &HotkeySettings, strict: bool) -> cg_core::Result<()> {
        self.problems.clear();
        let mut wanted = HashMap::new();
        for (name, text) in &settings.bindings {
            let Some(command) = Command::from_name(name) else {
                tracing::debug!(action = %name, "ignoring the shortcut of an unknown action");
                continue;
            };
            let Some(shortcut) = Shortcut::parse(text).filter(Shortcut::is_valid) else {
                self.problems.insert(name.clone(), Problem::Invalid);
                continue;
            };
            match wanted.entry(shortcut) {
                Entry::Occupied(first) => {
                    self.problems.insert(name.clone(), Problem::Duplicate(*first.get()));
                }
                Entry::Vacant(entry) => {
                    entry.insert(command);
                }
            }
        }

        let manager = match &self.manager {
            Ok(manager) if settings.enable_global && self.recording.is_none() => manager,
            _ => {
                self.unregister_all();
                let global = self.manager.is_ok() && settings.enable_global;
                self.local = if global { HashMap::new() } else { wanted };
                return Ok(());
            }
        };
        self.local.clear();
        let mut removed = None;
        self.registered.retain(|shortcut, registered| match wanted.get(shortcut) {
            Some(&command) => {
                registered.command = command;
                true
            }
            None => {
                unregister(manager, shortcut, registered.hotkey);
                removed = Some(registered.hotkey);
                false
            }
        });
        flush(manager, removed);
        for (shortcut, command) in wanted {
            if self.registered.contains_key(&shortcut) {
                continue;
            }
            let name = command.name();
            let Some(hotkey) = shortcut.hotkey() else {
                self.problems.insert(name.to_owned(), Problem::Invalid);
                continue;
            };
            let Err(e) = manager.register(hotkey) else {
                self.registered.insert(shortcut, Registered { hotkey, command });
                continue;
            };
            let in_use = matches!(e, global_hotkey::Error::AlreadyRegistered(_));
            if strict && previous.bindings.get(name) != settings.bindings.get(name) {
                let detail = if in_use {
                    t!("settings.hotkeys.in_use_detail", key = shortcut.to_string()).into_owned()
                } else {
                    format!("{shortcut}: {e}")
                };
                return Err(CoreError::new(ErrorKind::Hotkey, detail));
            }
            tracing::warn!(%shortcut, "cannot register the shortcut: {e}");
            let problem = if in_use { Problem::InUse } else { Problem::Failed(e.to_string()) };
            self.problems.insert(name.to_owned(), problem);
        }
        Ok(())
    }

    fn unregister_all(&mut self) {
        let Ok(manager) = &self.manager else { return };
        let mut removed = None;
        for (shortcut, registered) in self.registered.drain() {
            unregister(manager, &shortcut, registered.hotkey);
            removed = Some(registered.hotkey);
        }
        flush(manager, removed);
    }
}

fn unregister(manager: &GlobalHotKeyManager, shortcut: &Shortcut, hotkey: HotKey) {
    if let Err(e) = manager.unregister(hotkey) {
        tracing::warn!(%shortcut, "cannot unregister the shortcut: {e}");
    }
}

/// global-hotkey 在 X11 上注销时只把 XUngrabKey 放进缓冲区，要等下一个需要回复的请求才发出去，在那之前按键仍会被抓走。
/// 再注销一次刚注销的键：它查键码时的往返会把缓冲区送出去
fn flush(manager: &GlobalHotKeyManager, removed: Option<HotKey>) {
    if cfg!(target_os = "linux")
        && let Some(hotkey) = removed
    {
        let _ = manager.unregister(hotkey);
    }
}

/// 设置变化后交给 GPUI 线程重新注册，等注册的结果
struct HotkeyEffect {
    settings: watch::Receiver<Arc<AppSettings>>,
    ui: async_channel::Sender<(HotkeySettings, oneshot::Sender<cg_core::Result<()>>)>,
}

impl EffectHandler for HotkeyEffect {
    fn run(&self, _: Effects) -> BoxFuture<'_, cg_core::Result<()>> {
        Box::pin(async move {
            let settings = self.settings.borrow().hotkeys.clone();
            let (tx, rx) = oneshot::channel();
            if self.ui.send((settings, tx)).await.is_err() {
                return Ok(());
            }
            rx.await.unwrap_or(Ok(()))
        })
    }
}

/// 在 GPUI 主线程上调用：Windows 上 global-hotkey 依赖创建它的线程的消息循环
pub fn init(cx: &mut App) {
    let manager = if wayland(cx) {
        Err(Unavailable::Wayland)
    } else {
        GlobalHotKeyManager::new().map_err(|e| {
            tracing::warn!("global shortcuts are unavailable: {e}");
            Unavailable::Failed(e.to_string())
        })
    };
    let (pressed_tx, pressed_rx) = async_channel::unbounded();
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state() == HotKeyState::Pressed {
            let _ = pressed_tx.try_send(event.id());
        }
    }));
    cx.set_global(Hotkeys {
        manager,
        applied: HotkeySettings::default(),
        registered: HashMap::new(),
        local: HashMap::new(),
        problems: BTreeMap::new(),
        recording: None,
    });
    let settings = models::settings(cx).hotkeys.clone();
    let _ = cx.global_mut::<Hotkeys>().sync(&settings, false);
    cx.intercept_keystrokes(intercept).detach();

    cx.spawn(async move |cx| {
        while let Ok(id) = pressed_rx.recv().await {
            cx.update(|cx| on_pressed(id, cx));
        }
    })
    .detach();

    let core = super::core(cx);
    let (tx, rx) = async_channel::unbounded();
    core.register_effects(Effects::HOTKEYS, Arc::new(HotkeyEffect { settings: core.settings(), ui: tx }));
    cx.spawn(async move |cx| {
        while let Ok((settings, reply)) = rx.recv().await {
            let result = cx.update(|cx| cx.global_mut::<Hotkeys>().sync(&settings, true));
            let _ = reply.send(result);
        }
    })
    .detach();
}

fn wayland(cx: &App) -> bool {
    cfg!(target_os = "linux")
        && (cx.compositor_name() == "Wayland" || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()))
}

fn on_pressed(id: u32, cx: &mut App) {
    let hotkeys = cx.global::<Hotkeys>();
    if hotkeys.recording.is_some() {
        return;
    }
    let command = hotkeys.registered.values().find(|r| r.hotkey.id() == id).map(|r| r.command);
    if let Some(command) = command {
        super::run_shortcut(command, cx);
    }
}

fn intercept(event: &KeystrokeEvent, _: &mut Window, cx: &mut App) {
    let hotkeys = cx.global::<Hotkeys>();
    if let Some(command) = hotkeys.recording {
        cx.stop_propagation();
        record(command, &event.keystroke, cx);
        return;
    }
    // 输入框按 AltGr 等组合打字时不当作快捷键
    if hotkeys.local.is_empty() || event.input_preference == InputPreference::CharacterInput {
        return;
    }
    let command = Shortcut::from_keystroke(&event.keystroke).and_then(|s| hotkeys.local.get(&s).copied());
    if let Some(command) = command {
        cx.stop_propagation();
        super::run_shortcut(command, cx);
    }
}

fn record(command: Command, keystroke: &Keystroke, cx: &mut App) {
    if keystroke.key == "escape" {
        stop_recording(cx);
        return;
    }
    let Some(shortcut) = Shortcut::from_keystroke(keystroke) else { return };
    if !shortcut.is_valid() {
        notify::warning(t!("settings.hotkeys.need_modifier"), cx);
        return;
    }
    let text = shortcut.to_string();
    let settings = models::settings(cx);
    let taken =
        settings.hotkeys.bindings.iter().find(|(name, bound)| {
            name.as_str() != command.name() && Shortcut::parse(bound).as_ref() == Some(&shortcut)
        });
    if let Some((name, _)) = taken {
        let name = Command::from_name(name).map(label).unwrap_or_else(|| name.clone());
        notify::warning(t!("settings.hotkeys.conflict", key = text, name = name), cx);
        return;
    }
    if in_keymap(&shortcut, cx) {
        notify::warning(t!("settings.hotkeys.conflict_app", key = text), cx);
        return;
    }
    stop_recording(cx);
    let name = command.name();
    models::update_settings(cx, Timing::Immediate, move |s| {
        s.hotkeys.bindings.insert(name.to_owned(), text.clone());
    });
}

/// 与应用内的单键绑定相同，例如 Ctrl+Q、F5、输入框的 Ctrl+C
fn in_keymap(shortcut: &Shortcut, cx: &App) -> bool {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    keymap.bindings().any(|binding| match binding.keystrokes() {
        [stroke] => Shortcut::from_parts(stroke.modifiers(), stroke.key()).as_ref() == Some(shortcut),
        _ => false,
    })
}

/// 开始为 `command` 录入按键，录入期间注销系统热键
pub fn start_recording(command: Command, cx: &mut App) {
    let hotkeys = cx.global_mut::<Hotkeys>();
    hotkeys.recording = Some(command);
    hotkeys.resync();
}

/// 离开设置页、窗口失去焦点时调用，没有在录入时什么也不做
pub fn stop_recording(cx: &mut App) {
    if cx.try_global::<Hotkeys>().is_none_or(|h| h.recording.is_none()) {
        return;
    }
    let hotkeys = cx.global_mut::<Hotkeys>();
    hotkeys.recording = None;
    hotkeys.resync();
}

/// 在桌面环境中绑定快捷键用的命令
pub fn action_command(launcher: &Path, command: Command) -> String {
    let path = launcher.display().to_string();
    let path = if path.contains(char::is_whitespace) { format!("\"{path}\"") } else { path };
    format!("{path} --action {}", command.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut(text: &str) -> Shortcut {
        Shortcut::parse(text).unwrap_or_else(|| panic!("cannot parse {text}"))
    }

    #[test]
    fn parses_and_normalizes() {
        assert_eq!(shortcut("ctrl + alt + p").to_string(), "Ctrl+Alt+P");
        assert_eq!(shortcut("Shift+Control+f5").to_string(), "Ctrl+Shift+F5");
        assert_eq!(shortcut("Win+Option+pageup").to_string(), "Alt+Super+PageUp");
        assert_eq!(shortcut("CMD+,").to_string(), "Super+,");
        assert_eq!(shortcut("F13").to_string(), "F13");
        let expected = if cfg!(target_os = "macos") { "Super+Shift+P" } else { "Ctrl+Shift+P" };
        assert_eq!(normalize("CmdOrCtrl+Shift+P").as_deref(), Some(expected));
        assert_eq!(normalize("Shift+P"), None);
        for bad in ["", "Ctrl", "Ctrl+", "Ctrl++", "Ctrl+A+B", "Ctrl+F25", "Ctrl+Escape", "Ctrl+é"] {
            assert_eq!(Shortcut::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn canonical_keys_register() {
        let mut keys: Vec<String> = ('A'..='Z').chain('0'..='9').chain(PUNCTUATION.chars()).map(String::from).collect();
        keys.extend((1..=24).map(|n| format!("F{n}")));
        keys.extend(NAMED_KEYS.iter().map(|(_, name)| (*name).to_owned()));
        for key in keys {
            let text = format!("Ctrl+Alt+Shift+Super+{key}");
            let shortcut = shortcut(&text);
            assert_eq!(shortcut.to_string(), text);
            assert!(shortcut.hotkey().is_some(), "{text}");
        }
    }

    #[test]
    fn keystrokes() {
        let ctrl = Modifiers { control: true, ..Default::default() };
        let ctrl_shift = Modifiers { control: true, shift: true, ..Default::default() };
        let from = |modifiers: &Modifiers, key| Shortcut::from_parts(modifiers, key).map(|s| s.to_string());
        assert_eq!(from(&ctrl, "!").as_deref(), Some("Ctrl+Shift+1"));
        assert_eq!(from(&ctrl, "+").as_deref(), Some("Ctrl+Shift+="));
        assert_eq!(from(&ctrl_shift, "a").as_deref(), Some("Ctrl+Shift+A"));
        assert_eq!(from(&ctrl, "pagedown").as_deref(), Some("Ctrl+PageDown"));
        assert_eq!(from(&ctrl, "f12").as_deref(), Some("Ctrl+F12"));
        for key in ["shift", "control", "alt", "platform", "function", "escape", "é"] {
            assert_eq!(from(&ctrl, key), None, "{key}");
        }
    }

    #[test]
    fn needs_a_modifier() {
        assert!(shortcut("Ctrl+P").is_valid());
        assert!(shortcut("Alt+F").is_valid());
        assert!(shortcut("Super+1").is_valid());
        assert!(shortcut("F13").is_valid());
        assert!(shortcut("Shift+F24").is_valid());
        assert!(!shortcut("F").is_valid());
        assert!(!shortcut("F12").is_valid());
        assert!(!shortcut("Shift+P").is_valid());
    }

    #[test]
    fn action_commands() {
        let command = action_command(Path::new("/usr/bin/clash-maid"), Command::ToggleTun);
        assert_eq!(command, "/usr/bin/clash-maid --action toggle-tun");
        let command = action_command(Path::new("/home/a b/clash.AppImage"), Command::Quit);
        assert_eq!(command, "\"/home/a b/clash.AppImage\" --action quit");
    }
}
