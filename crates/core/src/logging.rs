//! 日志文件（docs/01-overview.md §8）：`app.log` 记录 tracing，`core.log` 记录内核输出，都按大小滚动；
//! 启动时清理过期的旧文件。
//!
//! 写文件在单独的线程中进行，队列满时丢弃，不会阻塞调用方。

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, SystemTime};

use cg_config::fs::with_suffix;
use cg_config::settings::{LogLevel, LoggingSettings};
use tracing::field::{Field, Visit};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry, fmt, reload};

/// 设置后覆盖日志级别，写法同 `RUST_LOG`
pub const LOG_ENV: &str = "CLASH_MAID_LOG";
pub const APP_LOG: &str = "app.log";
pub const CORE_LOG: &str = "core.log";
/// 写日志的线程跟不上时丢弃新记录
const QUEUE: usize = 4096;
const MIB: u64 = 1024 * 1024;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// 本项目的 crate 按设置的级别记录，依赖只记录警告以上
const OWN_TARGETS: &[&str] = &["clash_maid", "cg_core", "cg_config", "cg_mihomo", "cg_platform", "cg_service_ipc"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: u64,
    /// 除当前文件外保留的旧文件数
    pub max_files: u32,
}

impl Limits {
    pub fn from_settings(settings: &LoggingSettings) -> Self {
        Self { max_bytes: u64::from(settings.max_file_mb.max(1)) * MIB, max_files: settings.max_files }
    }
}

enum Message {
    Write(Vec<u8>),
    Limits(Limits),
}

/// 由后台线程写入的滚动文件。可以克隆，全部丢弃后线程退出。
#[derive(Clone)]
pub struct FileSink {
    tx: SyncSender<Message>,
}

impl FileSink {
    /// 在当前线程打开文件，打不开时直接返回错误
    pub fn open(path: PathBuf, limits: Limits) -> io::Result<Self> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let file = RotatingFile::open(path, limits)?;
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        std::thread::Builder::new().name(format!("log-{name}")).spawn(move || write_loop(file, rx))?;
        Ok(Self { tx })
    }

    /// 写入一条完整的记录（包括结尾的换行）
    pub fn write(&self, record: Vec<u8>) {
        // 队列满时丢弃；线程因写入失败退出后也不再报错
        let _ = self.tx.try_send(Message::Write(record));
    }

    /// 之后的滚动按新的限制进行
    pub fn set_limits(&self, limits: Limits) {
        let _ = self.tx.send(Message::Limits(limits));
    }
}

fn write_loop(mut file: RotatingFile, rx: Receiver<Message>) {
    for message in rx {
        match message {
            Message::Write(record) => {
                if let Err(e) = file.write(&record) {
                    // 应用日志写不进去时这条警告也会丢失，只能输出到 stderr
                    eprintln!("cannot write {}: {e}", file.path.display());
                    return;
                }
            }
            Message::Limits(limits) => file.limits = limits,
        }
    }
}

struct RotatingFile {
    path: PathBuf,
    limits: Limits,
    file: File,
    size: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, limits: Limits) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = open_append(&path)?;
        let size = file.metadata()?.len();
        Ok(Self { path, limits, file, size })
    }

    fn write(&mut self, record: &[u8]) -> io::Result<()> {
        let len = record.len() as u64;
        if self.size > 0 && self.size + len > self.limits.max_bytes {
            self.rotate()?;
        }
        self.file.write_all(record)?;
        self.size += len;
        Ok(())
    }

    /// app.log → app.log.1 → … → app.log.<max_files>，最旧的被删除
    fn rotate(&mut self) -> io::Result<()> {
        let path = &self.path;
        let numbered = |n: u32| with_suffix(path, &format!(".{n}"));
        if self.limits.max_files == 0 {
            self.file = OpenOptions::new().write(true).truncate(true).open(path)?;
        } else {
            let _ = fs::remove_file(numbered(self.limits.max_files));
            for n in (1..self.limits.max_files).rev() {
                let _ = fs::rename(numbered(n), numbered(n + 1));
            }
            fs::rename(path, numbered(1))?;
            self.file = open_append(path)?;
        }
        self.size = 0;
        Ok(())
    }
}

pub(crate) fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// tracing 每条事件取一次 writer，丢弃时把整条记录交给 [`FileSink`]
struct SinkWriter(FileSink);

struct Record<'a> {
    sink: &'a FileSink,
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for SinkWriter {
    type Writer = Record<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Record { sink: &self.0, buf: Vec::with_capacity(256) }
    }
}

impl Write for Record<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Record<'_> {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.sink.write(std::mem::take(&mut self.buf));
        }
    }
}

/// 本地时间，精确到毫秒
#[derive(Clone, Copy)]
struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", jiff::ZonedDateTime::now().strftime("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

struct Logger {
    filter: reload::Handle<EnvFilter, Registry>,
    sink: Option<FileSink>,
    /// 级别由环境变量指定，不跟随设置
    pinned: bool,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// 安装全局的 tracing subscriber：写入 `<logs_dir>/app.log` 和 stderr。日志文件打不开时只写 stderr。
/// 只有第一次调用有效。
pub fn init(logs_dir: &Path, settings: &LoggingSettings) {
    let env = std::env::var(LOG_ENV).ok().and_then(|spec| EnvFilter::try_new(spec).ok());
    let pinned = env.is_some();
    let (filter, handle) = reload::Layer::new(env.unwrap_or_else(|| filter(settings.level)));
    let (sink, error) = match FileSink::open(logs_dir.join(APP_LOG), Limits::from_settings(settings)) {
        Ok(sink) => (Some(sink), None),
        Err(e) => (None, Some(e)),
    };
    let file = sink.clone().map(|sink| {
        DropGpuiTeardownNoise(
            fmt::layer().with_timer(LocalTime).with_ansi(false).with_thread_names(true).with_writer(SinkWriter(sink)),
        )
    });
    let stderr = DropGpuiTeardownNoise(
        fmt::layer().with_timer(LocalTime).with_ansi(io::stderr().is_terminal()).with_writer(io::stderr),
    );
    if tracing_subscriber::registry().with(filter).with(file).with(stderr).try_init().is_err() {
        return;
    }
    let _ = LOGGER.set(Logger { filter: handle, sink, pinned });
    if let Some(e) = error {
        tracing::warn!("cannot open the app log in {}: {e}", logs_dir.display());
    }
}

/// 设置变化时调用：调整级别和 app.log 的滚动限制
pub fn apply(settings: &LoggingSettings) {
    let Some(logger) = LOGGER.get() else { return };
    if !logger.pinned
        && let Err(e) = logger.filter.reload(filter(settings.level))
    {
        tracing::warn!("cannot change the log level: {e}");
    }
    if let Some(sink) = &logger.sink {
        sink.set_limits(Limits::from_settings(settings));
    }
}

fn filter(level: LogLevel) -> EnvFilter {
    let others = if level == LogLevel::Error { "error" } else { "warn" };
    let mut spec = others.to_owned();
    for target in OWN_TARGETS {
        spec.push_str(&format!(",{target}={}", level.as_str()));
    }
    EnvFilter::new(spec)
}

/// 过滤上游 gpui-pre 在 Windows 上销毁窗口时的已知无害错误：
/// - `DirectManipulationHandler::drop` 在 `DestroyWindow` 之后调用 `Deactivate` 报 `0x80070578`；
/// - `WindowsWindow::drop` 未清理 `active_status_change` 回调，导致 `WM_ACTIVATE` 在窗口移除后报 `window not found`。
///
/// `tracing-log` 的 `dispatch_record` 直接走 `dispatch.event`，不会调用 `event_enabled`，
/// 所以通过包装输出层在 `on_event` 处精确拦截。
struct DropGpuiTeardownNoise<L>(L);

impl<S, L> Layer<S> for DropGpuiTeardownNoise<L>
where
    S: tracing::Subscriber,
    L: Layer<S>,
{
    fn on_register_dispatch(&self, collector: &tracing::Dispatch) {
        self.0.on_register_dispatch(collector);
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        self.0.on_layer(subscriber);
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>, ctx: Context<'_, S>) -> bool {
        self.0.enabled(metadata, ctx)
    }

    fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, span: &tracing::span::Id, values: &tracing::span::Record<'_>, ctx: Context<'_, S>) {
        self.0.on_record(span, values, ctx);
    }

    fn on_follows_from(&self, span: &tracing::span::Id, follows: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_follows_from(span, follows, ctx);
    }

    fn event_enabled(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) -> bool {
        !is_gpui_teardown_noise_event(event) && self.0.event_enabled(event, ctx)
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        if !is_gpui_teardown_noise_event(event) {
            self.0.on_event(event, ctx);
        }
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_exit(id, ctx);
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_close(id, ctx);
    }

    fn on_id_change(&self, old: &tracing::span::Id, new: &tracing::span::Id, ctx: Context<'_, S>) {
        self.0.on_id_change(old, new, ctx);
    }

    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        self.0.max_level_hint()
    }
}

#[derive(Default)]
struct LogEventVisitor {
    file: Option<String>,
    message: String,
}

impl Visit for LogEventVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "log.file" {
            self.file = Some(value.to_owned());
        } else if field.name() == "message" {
            self.message.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        }
    }
}

fn is_gpui_teardown_noise_event(event: &tracing::Event<'_>) -> bool {
    if *event.metadata().level() != tracing::Level::ERROR || event.metadata().target() != "log" {
        return false;
    }
    let mut visitor = LogEventVisitor::default();
    event.record(&mut visitor);
    is_gpui_teardown_noise(visitor.file.as_deref(), &visitor.message)
}

fn is_gpui_teardown_noise(file: Option<&str>, message: &str) -> bool {
    let Some(file) = file else { return false };
    let is_gpui_windows = file.contains("gpui-pre-windows") || file.contains("gpui_windows");
    let is_gpui = file.contains("gpui-pre") || file.contains("gpui");
    if is_gpui_windows && file.ends_with("direct_manipulation.rs") && message.contains("0x80070578") {
        return true;
    }
    if is_gpui
        && file.ends_with("window.rs")
        && message.starts_with("handling active status change for window ")
        && message.ends_with(": window not found")
    {
        return true;
    }
    false
}

/// 删除超过 `keep_days` 天没有修改的旧日志：滚动出来的 `*.log.<n>` 和其他 `*.log`。
/// 正在写的 app.log、core.log 不删。`keep_days` 为 0 时不清理。返回删除的文件数。
pub fn prune(logs_dir: &Path, keep_days: u32, now: SystemTime) -> io::Result<usize> {
    if keep_days == 0 {
        return Ok(0);
    }
    let max_age = DAY * keep_days;
    let mut removed = 0;
    for entry in fs::read_dir(logs_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_old_log(name) {
            continue;
        }
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified().map(|modified| meta.is_file() && modified + max_age < now));
        match expired {
            Ok(true) => match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(e) => tracing::debug!("cannot remove {name}: {e}"),
            },
            Ok(false) => {}
            Err(e) => tracing::debug!("cannot inspect {name}: {e}"),
        }
    }
    Ok(removed)
}

fn is_old_log(name: &str) -> bool {
    if name == APP_LOG || name == CORE_LOG {
        return false;
    }
    match name.rsplit_once(".log.") {
        Some((_, n)) => !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()),
        None => name.ends_with(".log"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("core.log");
        let mut f = RotatingFile::open(path.clone(), Limits { max_bytes: 10, max_files: 2 }).unwrap();
        for line in ["aaaa\n", "bbbb\n", "cccc\n", "dddd\n", "eeee\n"] {
            f.write(line.as_bytes()).unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "eeee\n");
        assert_eq!(fs::read_to_string(with_suffix(&path, ".1")).unwrap(), "cccc\ndddd\n");
        assert_eq!(fs::read_to_string(with_suffix(&path, ".2")).unwrap(), "aaaa\nbbbb\n");
        assert!(!with_suffix(&path, ".3").exists());

        // 不保留旧文件时原地清空
        f.limits = Limits { max_bytes: 10, max_files: 0 };
        f.write(b"ffffffff\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "ffffffff\n");
        assert_eq!(fs::read_to_string(with_suffix(&path, ".1")).unwrap(), "cccc\ndddd\n");
    }

    #[test]
    fn sink_writes_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("logs").join("app.log");
        let sink = FileSink::open(path.clone(), Limits { max_bytes: MIB, max_files: 1 }).unwrap();
        let writer = SinkWriter(sink);
        for i in 0..3 {
            let mut record = writer.make_writer();
            write!(record, "line ").unwrap();
            writeln!(record, "{i}").unwrap();
        }
        drop(writer);
        // 线程在所有发送端丢弃后写完退出
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&path).unwrap() != "line 0\nline 1\nline 2\n" {
            assert!(std::time::Instant::now() < deadline, "{:?}", fs::read_to_string(&path));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn prunes_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let names = ["app.log", "app.log.1", "core.log", "core.log.3", "panic-20261201.log", "notes.txt", "app.log.x"];
        for name in names {
            fs::write(tmp.path().join(name), "x").unwrap();
        }
        let now = SystemTime::now();
        assert_eq!(prune(tmp.path(), 0, now + DAY * 30).unwrap(), 0);
        assert_eq!(prune(tmp.path(), 7, now + DAY * 6).unwrap(), 0);
        assert_eq!(prune(tmp.path(), 7, now + DAY * 8).unwrap(), 3);
        let mut left: Vec<_> =
            fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["app.log", "app.log.x", "core.log", "notes.txt"]);
    }

    #[test]
    fn default_filter() {
        let directives = |level| filter(level).to_string().split(',').map(str::to_owned).collect::<Vec<_>>();
        let debug = directives(LogLevel::Debug);
        assert_eq!(debug.len(), OWN_TARGETS.len() + 1, "{debug:?}");
        assert!(debug.iter().any(|d| d == "warn") && debug.iter().any(|d| d == "cg_core=debug"), "{debug:?}");
        let error = directives(LogLevel::Error);
        assert!(error.iter().any(|d| d == "error") && error.iter().any(|d| d == "clash_maid=error"), "{error:?}");
    }

    #[test]
    fn filters_known_gpui_teardown_noise() {
        assert!(is_gpui_teardown_noise(
            Some(r"D:\.cargo\gpui-pre-windows-0.3.15\src\direct_manipulation.rs"),
            "无效的窗口句柄。 (0x80070578)",
        ));
        assert!(is_gpui_teardown_noise(
            Some(r"D:\.cargo\gpui-pre-0.3.15\src\window.rs"),
            "handling active status change for window WindowId(1v11): window not found",
        ));
        assert!(!is_gpui_teardown_noise(
            Some(r"D:\.cargo\gpui-pre-windows-0.3.15\src\window.rs"),
            "failed to get window placement: 无效的窗口句柄。 (0x80070578)",
        ));
        assert!(!is_gpui_teardown_noise(Some("crates/app/src/app/window.rs"), "无效的窗口句柄。 (0x80070578)"));
        assert!(!is_gpui_teardown_noise(None, "无效的窗口句柄。 (0x80070578)"));
    }
}
