//! 导出诊断信息（docs/01-overview.md §8）：系统和版本、内核与系统代理的状态、脱敏后的设置和运行配置、
//! 最近的日志，打成一个 zip。
//!
//! 所有内容都经过 [`cg_config::redact`]，用户目录换成 `~`；内核日志里记录访问了哪些网站的行整行去掉。

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use cg_config::fs::{with_suffix, write_atomic};
use cg_config::{AppSettings, ClashBase, DnsConfig, Profiles, redact};
use chrono::{DateTime, Local};
use serde::Serialize;
use serde_yaml_ng::{Mapping, Value};

use super::AppCore;
use crate::core::manager::{CoreState, RunState};
use crate::error::CoreError;
use crate::logging::{APP_LOG, CORE_LOG};
use crate::runtime::RuntimeConfig;
use crate::sysproxy::SysProxyStatus;
use crate::task::CoreTask;
use crate::zip::ZipWriter;

/// 日志最多带上结尾的这么多字节，当前文件不够时接着取滚动出去的旧文件
const APP_LOG_BYTES: u64 = 2 << 20;
const CORE_LOG_BYTES: u64 = 1 << 20;
/// 滚动出去的旧文件最多看到 `.9`
const MAX_ROTATED: u32 = 9;
/// 最近几次崩溃的记录，每份最多的字节数
const PANIC_LOGS: usize = 5;
const PANIC_LOG_BYTES: u64 = 256 << 10;
/// 内核日志中含这些内容的行记录了访问的网站：连接、DNS 查询、嗅探
const BROWSING_MARKERS: [&str; 3] = ["-->", "[DNS", "[Sniffer]"];
const PROXY_ENV: [&str; 8] =
    ["http_proxy", "https_proxy", "all_proxy", "no_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

impl AppCore {
    /// 把诊断包写到 `path`（0600）。`about` 是界面补充的信息，例如版本、界面库、语言、显卡，写在 info.yaml 的 app 下
    pub fn export_diagnostics(&self, path: PathBuf, about: Vec<(String, String)>) -> CoreTask<()> {
        let inner = &self.inner;
        let stores = &inner.stores;
        let snapshot = Snapshot {
            about,
            data_dir: inner.paths.data_dir().to_owned(),
            portable: inner.paths.is_portable(),
            logs_dir: inner.paths.logs_dir(),
            run: self.run_state().borrow().clone(),
            sysproxy: inner.sysproxy.status().borrow().clone(),
            runtime: self.runtime_config().borrow().clone(),
            settings: stores.settings.get(),
            base: stores.base.get(),
            dns: stores.dns.get(),
            profiles: stores.profiles.get(),
        };
        CoreTask::spawn(&inner.rt, async move {
            tokio::task::spawn_blocking(move || {
                let data = snapshot.zip(Local::now());
                write_atomic(&path, &data, false)
                    .map_err(|e| CoreError::from(e).context(format!("writing {}", path.display())))
            })
            .await?
        })
    }
}

struct Snapshot {
    about: Vec<(String, String)>,
    data_dir: PathBuf,
    portable: bool,
    logs_dir: PathBuf,
    run: Arc<RunState>,
    sysproxy: SysProxyStatus,
    runtime: Option<Arc<RuntimeConfig>>,
    settings: Arc<AppSettings>,
    base: Arc<ClashBase>,
    dns: Arc<DnsConfig>,
    profiles: Arc<Profiles>,
}

impl Snapshot {
    fn zip(&self, now: DateTime<Local>) -> Vec<u8> {
        let scrub = Scrub::new(std::env::home_dir());
        let mut zip = ZipWriter::new(now.naive_local());
        let add_yaml = |zip: &mut ZipWriter, name: &str, mut value: Value| {
            redact::value(&mut value);
            zip.add(name, scrub.home(yaml(&value)).as_bytes());
        };
        add_yaml(&mut zip, "info.yaml", self.info(now));
        add_yaml(&mut zip, "settings.yaml", to_value(&*self.settings));
        add_yaml(&mut zip, "clash-base.yaml", to_value(&*self.base));
        add_yaml(&mut zip, "dns.yaml", to_value(&*self.dns));
        add_yaml(&mut zip, "profiles.yaml", to_value(&*self.profiles));
        if let Some(runtime) = &self.runtime {
            add_yaml(&mut zip, "runtime.yaml", redact::runtime_config(&runtime.config));
        }

        if let Some(log) = recent_log(&self.logs_dir, APP_LOG, APP_LOG_BYTES) {
            zip.add(&format!("logs/{APP_LOG}"), scrub.text(&log).as_bytes());
        }
        if let Some(log) = recent_log(&self.logs_dir, CORE_LOG, CORE_LOG_BYTES) {
            let (log, removed) = drop_browsing(&log);
            let note = format!("# lines about connections and DNS queries removed: {removed}\n");
            zip.add(&format!("logs/{CORE_LOG}"), (note + &scrub.text(&log)).as_bytes());
        }
        for path in panic_logs(&self.logs_dir) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Ok((log, _)) = tail(&path, PANIC_LOG_BYTES) {
                zip.add(&format!("logs/{name}"), scrub.text(&String::from_utf8_lossy(&log)).as_bytes());
            }
        }
        zip.finish()
    }

    fn info(&self, now: DateTime<Local>) -> Value {
        let mut app: Mapping = self.about.iter().map(|(k, v)| (k.as_str().into(), v.as_str().into())).collect();
        app.insert("data-dir".into(), self.data_dir.display().to_string().into());
        app.insert("portable".into(), self.portable.into());
        let run = &*self.run;
        let core = map([
            ("state", core_state(&run.core)),
            ("version", optional(run.core_version.clone())),
            ("path", optional(run.core_path.as_ref().map(|p| p.display().to_string()))),
            ("channel", to_value(&run.channel)),
            ("service", format!("{:?}", run.service).into()),
            ("elevated", run.is_elevated.into()),
            ("tun-capable", run.tun_capable.into()),
            ("controller", run.controller.to_string().into()),
        ]);
        let status = &self.sysproxy;
        let sysproxy = map([
            ("backend", optional(status.backend.map(|b| format!("{b:?}")))),
            ("honored", status.honored.into()),
            ("applied", optional(status.applied.as_ref().map(|a| format!("{a:?}")))),
            ("no-port", status.no_port.into()),
            ("guard-paused", status.guard_paused.into()),
            ("error", optional(status.error.clone())),
        ]);
        let runtime = self.runtime.as_ref().map_or(Value::Null, |r| {
            map([
                ("generated", time(r.generated_at).into()),
                ("profile", optional(r.profile_uid.as_ref().map(ToString::to_string))),
                ("dns-override", format!("{:?}", r.dns_override).into()),
                ("tun-forced-off", r.tun_forced_off.into()),
                ("discarded-keys", to_value(&r.discarded_keys)),
                ("warnings", to_value(&r.warnings)),
            ])
        });
        let env = |name: &str| optional(std::env::var(name).ok().filter(|v| !v.is_empty()));
        let proxy_env = Value::Mapping(
            PROXY_ENV.iter().map(|name| (Value::from(*name), env(name))).filter(|(_, v)| !v.is_null()).collect(),
        );
        map([
            ("generated", now.format("%Y-%m-%d %H:%M:%S %:z").to_string().into()),
            ("app", Value::Mapping(app)),
            (
                "system",
                map([
                    ("os", cg_platform::os::name().into()),
                    ("arch", std::env::consts::ARCH.into()),
                    ("kernel", optional(kernel_release())),
                    ("desktop", env("XDG_CURRENT_DESKTOP")),
                    ("session", env("XDG_SESSION_TYPE")),
                    ("lang", env("LANG")),
                    ("proxy-env", proxy_env),
                ]),
            ),
            ("core", core),
            ("system-proxy", sysproxy),
            ("runtime", runtime),
        ])
    }
}

/// 隐藏链接里的敏感部分，用户目录换成 `~`
struct Scrub {
    /// 用户目录，以及 Debug 输出中转义过的写法
    homes: Vec<String>,
}

impl Scrub {
    fn new(home: Option<PathBuf>) -> Self {
        let home = home.map(|h| h.display().to_string()).filter(|h| h.len() > 1);
        let mut homes: Vec<String> = home.into_iter().collect();
        if let Some(escaped) = homes.first().map(|h| h.replace('\\', "\\\\")).filter(|e| !homes.contains(e)) {
            // 先换长的
            homes.insert(0, escaped);
        }
        Self { homes }
    }

    fn text(&self, text: &str) -> String {
        self.home(redact::text(text))
    }

    fn home(&self, mut text: String) -> String {
        for home in &self.homes {
            text = text.replace(home.as_str(), "~");
        }
        text
    }
}

fn core_state(state: &CoreState) -> Value {
    match state {
        CoreState::Stopped => "stopped".into(),
        CoreState::Starting { mode } => format!("starting ({mode:?})").into(),
        CoreState::Running { mode, pid, version, since } => {
            let pid = pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
            format!("running ({mode:?}), pid {pid}, {version}, since {}", time(*since)).into()
        }
        CoreState::Reloading { mode } => format!("reloading ({mode:?})").into(),
        CoreState::Stopping => "stopping".into(),
        CoreState::Crashed { error, attempt, .. } => format!("crashed, restart attempt {attempt}: {error}").into(),
        CoreState::Failed { error, last_output } => {
            map([("failed", error.to_string().into()), ("last-output", to_value(last_output))])
        }
    }
}

/// 值为空的项不写
fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Mapping(entries.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.into(), v)).collect())
}

fn optional(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::from)
}

fn to_value(value: &impl Serialize) -> Value {
    serde_yaml_ng::to_value(value).unwrap_or_else(|e| format!("cannot serialize: {e}").into())
}

fn yaml(value: &Value) -> String {
    serde_yaml_ng::to_string(value).unwrap_or_else(|e| format!("# cannot serialize: {e}\n"))
}

fn time(time: SystemTime) -> String {
    DateTime::<Local>::from(time).format("%Y-%m-%d %H:%M:%S %:z").to_string()
}

fn kernel_release() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_owned())
}

/// `name` 结尾最多 `budget` 字节，不够时接着取 `name.1`、`name.2`……，按时间先后拼起来
fn recent_log(dir: &Path, name: &str, mut budget: u64) -> Option<String> {
    let mut parts = Vec::new();
    for n in 0..=MAX_ROTATED {
        if budget == 0 {
            break;
        }
        let path = if n == 0 { dir.join(name) } else { with_suffix(&dir.join(name), &format!(".{n}")) };
        let Ok((part, whole)) = tail(&path, budget) else { break };
        budget = if whole { budget - part.len() as u64 } else { 0 };
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    parts.reverse();
    Some(String::from_utf8_lossy(&parts.concat()).into_owned())
}

/// 文件结尾最多 `max` 字节，截断时从下一个完整的行开始。第二项表示读到了整个文件
fn tail(path: &Path, max: u64) -> io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    file.take(max).read_to_end(&mut data)?;
    if start > 0 {
        let line = data.iter().position(|&b| b == b'\n').map_or(data.len(), |i| i + 1);
        data.drain(..line);
    }
    Ok((data, start == 0))
}

/// 去掉记录了访问哪些网站的行，返回剩下的内容和去掉的行数
fn drop_browsing(log: &str) -> (String, usize) {
    let mut removed = 0;
    let kept = log
        .split_inclusive('\n')
        .filter(|line| {
            let browsing = BROWSING_MARKERS.iter().any(|m| line.contains(m));
            removed += usize::from(browsing);
            !browsing
        })
        .collect();
    (kept, removed)
}

/// 最近的几份 `panic-<时间>.log`，新的在前
fn panic_logs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("panic-") && n.ends_with(".log"))
        })
        .collect();
    // 文件名里的时间戳按字典序就是时间顺序
    logs.sort_unstable_by(|a, b| b.cmp(a));
    logs.truncate(PANIC_LOGS);
    logs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_end_of_rotated_logs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(APP_LOG);
        fs::write(&log, "new 1\nnew 2\n").unwrap();
        fs::write(with_suffix(&log, ".1"), "old 1\nold 2\nold 3\n").unwrap();
        fs::write(with_suffix(&log, ".2"), "older\n").unwrap();
        assert_eq!(recent_log(dir.path(), APP_LOG, 1 << 20).unwrap(), "older\nold 1\nold 2\nold 3\nnew 1\nnew 2\n");
        // 截断的那一行不要
        assert_eq!(recent_log(dir.path(), APP_LOG, 12 + 8).unwrap(), "old 3\nnew 1\nnew 2\n");
        assert_eq!(recent_log(dir.path(), APP_LOG, 8).unwrap(), "new 2\n");
        assert_eq!(recent_log(dir.path(), CORE_LOG, 100), None);
    }

    #[test]
    fn drops_browsing_history() {
        let log = "starting mihomo\n\
                   time=\"t\" level=info msg=\"[TCP] 127.0.0.1:1 --> example.com:443 match Match using DIRECT\"\n\
                   time=\"t\" level=debug msg=\"[DNS] example.com --> [1.2.3.4]\"\n\
                   time=\"t\" level=warning msg=\"Start initial Compatible provider default\"\n";
        let (kept, removed) = drop_browsing(log);
        assert_eq!(removed, 2);
        assert_eq!(
            kept,
            "starting mihomo\ntime=\"t\" level=warning msg=\"Start initial Compatible provider default\"\n"
        );
    }

    #[test]
    fn hides_the_home_directory() {
        let scrub = Scrub::new(Some(PathBuf::from(r"C:\Users\someone")));
        let text = r#"path C:\Users\someone\AppData and debug "C:\\Users\\someone\\x" from https://u:p@h/"#;
        assert_eq!(scrub.text(text), r#"path ~\AppData and debug "~\\x" from https://***@h/"#);
        let scrub = Scrub::new(Some(PathBuf::from("/home/someone")));
        assert_eq!(scrub.home("/home/someone/.local/share".into()), "~/.local/share");
        assert_eq!(Scrub::new(Some(PathBuf::from("/"))).home("/etc".into()), "/etc");
    }

    #[test]
    fn writes_a_redacted_archive() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(logs.join(CORE_LOG), "msg=\"[TCP] a --> b\"\nready\n").unwrap();
        for stamp in ["20261201-100000", "20261202-100000"] {
            fs::write(logs.join(format!("panic-{stamp}.log")), "boom").unwrap();
        }
        let mut settings = AppSettings::default();
        settings.core.external_controller.secret = "s3cret".into();
        settings.backup.webdav_url = "https://dav.example.com/remote.php".into();
        let snapshot = Snapshot {
            about: vec![("version".into(), "1.2.3".into())],
            data_dir: dir.path().into(),
            portable: false,
            logs_dir: logs,
            run: Arc::new(RunState {
                core: CoreState::Stopped,
                service: crate::core::manager::ServiceHealth::Unknown,
                is_elevated: false,
                tun_capable: false,
                controller: cg_mihomo::Endpoint::Tcp {
                    base: "http://127.0.0.1:9097/".parse().unwrap(),
                    secret: Some("s3cret".into()),
                },
                core_version: None,
                core_path: None,
                channel: Default::default(),
            }),
            sysproxy: SysProxyStatus::default(),
            runtime: None,
            settings: Arc::new(settings),
            base: Default::default(),
            dns: Default::default(),
            profiles: Default::default(),
        };
        let data = snapshot.zip(Local::now());
        let entries = crate::zip::tests::read(&data);
        let names: Vec<_> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "info.yaml",
                "settings.yaml",
                "clash-base.yaml",
                "dns.yaml",
                "profiles.yaml",
                "logs/core.log",
                "logs/panic-20261202-100000.log",
                "logs/panic-20261201-100000.log"
            ]
        );
        let text = |name: &str| {
            let (_, data) = entries.iter().find(|(n, _)| n == name).unwrap();
            String::from_utf8(data.clone()).unwrap()
        };
        let info: Value = serde_yaml_ng::from_str(&text("info.yaml")).unwrap();
        assert_eq!(info["app"]["version"], "1.2.3");
        assert_eq!(info["core"]["controller"], "http://127.0.0.1:9097/");
        let all: String = entries.iter().map(|(_, d)| String::from_utf8_lossy(d)).collect();
        assert!(!all.contains("s3cret") && !all.contains("dav.example.com"), "{all}");
        assert_eq!(text("logs/core.log"), "# lines about connections and DNS queries removed: 1\nready\n");
    }
}
