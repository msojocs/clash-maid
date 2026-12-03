//! ConfigStore：持久化文件的内存快照、原子落盘、发布与回滚（docs/04-config.md §4、§8.1）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_yaml_ng::{Mapping, Value};
use tokio::sync::{Mutex, watch};

use crate::fs::{backup_path, with_suffix, write_atomic};
use crate::yaml::parse_mapping;
use crate::{ConfigError, Result};

/// 把版本 v 的原始 Mapping 升级到 v + 1
pub type Migration = fn(&mut Mapping) -> Result<(), String>;

/// 可以由 `ConfigStore` 管理的文件内容
pub trait Persist: Clone + Default + PartialEq + Serialize + DeserializeOwned + Send + Sync + 'static {
    /// 当前结构版本，从 1 开始。文件中没有 `version` 键时按 1 处理。
    const VERSION: u32;
    /// `MIGRATIONS[v - 1]` 把版本 v 升级到 v + 1，长度必须是 `VERSION - 1`
    const MIGRATIONS: &'static [Migration] = &[];

    /// 写盘前的校验，失败时整个修改作废
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// 一次修改前后的两份快照，由调用者计算副作用
#[derive(Debug)]
pub struct Change<T> {
    pub old: Arc<T>,
    pub new: Arc<T>,
}

impl<T> Change<T> {
    /// 值没有变化，没有写盘也没有发布
    pub fn is_noop(&self) -> bool {
        Arc::ptr_eq(&self.old, &self.new)
    }
}

impl<T> Clone for Change<T> {
    fn clone(&self) -> Self {
        Self { old: self.old.clone(), new: self.new.clone() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadSource {
    File,
    /// 主文件损坏，用了 `.bak`
    Backup,
    /// 文件不存在，或者主文件和备份都无法解析
    #[default]
    Default,
}

/// 加载过程中发生的事情，供 UI 提示
#[derive(Clone, Debug, Default)]
pub struct LoadReport {
    pub source: LoadSource,
    /// 无法解析、已经改名为 `.broken-<时间戳>` 的文件
    pub broken: Vec<PathBuf>,
    pub errors: Vec<String>,
    pub migrated_from: Option<u32>,
    /// 文件由更新版本的程序写入，本次以只读方式运行
    pub newer_version: Option<u32>,
}

pub struct ConfigStore<T> {
    path: PathBuf,
    current: ArcSwap<T>,
    tx: watch::Sender<Arc<T>>,
    write: Mutex<()>,
    read_only: bool,
}

impl<T> std::fmt::Debug for ConfigStore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigStore").field("path", &self.path).field("read_only", &self.read_only).finish()
    }
}

struct Decoded<T> {
    value: T,
    version: u32,
}

impl<T: Persist> ConfigStore<T> {
    /// 从文件加载，任何情况下都能得到一个可用的 store。启动时调用，会同步读写文件。
    pub fn load(path: impl Into<PathBuf>) -> (Self, LoadReport) {
        let path = path.into();
        let mut report = LoadReport::default();
        let value = load_value::<T>(&path, &mut report);
        let read_only = report.newer_version.is_some();
        let value = Arc::new(value);
        let store = Self {
            path,
            current: ArcSwap::new(value.clone()),
            tx: watch::Sender::new(value),
            write: Mutex::new(()),
            read_only,
        };
        (store, report)
    }

    /// 不关联文件的内存 store 不需要；测试用 `load` 加临时目录即可
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn get(&self) -> Arc<T> {
        self.current.load_full()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<T>> {
        self.tx.subscribe()
    }

    /// 克隆当前值 → 修改 → 校验 → 原子落盘 → 发布
    pub async fn update(&self, f: impl FnOnce(&mut T)) -> Result<Change<T>> {
        self.try_update(|v| {
            f(v);
            Ok::<_, ConfigError>(())
        })
        .await
        .map(|(change, ())| change)
    }

    /// 修改函数可以失败（例如“不能删除当前订阅”），失败时什么都不发生
    pub async fn try_update<R, E>(&self, f: impl FnOnce(&mut T) -> Result<R, E>) -> Result<(Change<T>, R), E>
    where
        E: From<ConfigError>,
    {
        let _guard = self.write.lock().await;
        let old = self.current.load_full();
        let mut value = T::clone(&old);
        let ret = f(&mut value)?;
        if value == *old {
            return Ok((Change { old: old.clone(), new: old }, ret));
        }
        value.validate().map_err(ConfigError::Invalid)?;
        let new = Arc::new(value);
        self.persist(&new).await?;
        self.publish(new.clone());
        Ok((Change { old, new }, ret))
    }

    /// 副作用执行失败时恢复到修改前。如果之后又有新的修改，就不再覆盖，返回 false。
    pub async fn revert(&self, change: &Change<T>) -> Result<bool> {
        let _guard = self.write.lock().await;
        if change.is_noop() || !Arc::ptr_eq(&self.current.load(), &change.new) {
            return Ok(false);
        }
        self.persist(&change.old).await?;
        self.publish(change.old.clone());
        Ok(true)
    }

    /// 整体替换，例如导入或恢复备份
    pub async fn replace(&self, value: T) -> Result<Change<T>> {
        self.update(|v| *v = value).await
    }

    /// 重新读取磁盘上的文件（用户手工编辑之后）。解析失败时保持原值并返回错误。
    pub async fn reload(&self) -> Result<Change<T>> {
        let _guard = self.write.lock().await;
        let path = self.path.clone();
        let decoded = blocking(move || {
            let text = fs::read_to_string(&path).map_err(|e| ConfigError::io(&path, e))?;
            decode::<T>(&path, &text)
        })
        .await?;
        let old = self.current.load_full();
        if decoded.value == *old {
            return Ok(Change { old: old.clone(), new: old });
        }
        decoded.value.validate().map_err(ConfigError::Invalid)?;
        let new = Arc::new(decoded.value);
        self.publish(new.clone());
        Ok(Change { old, new })
    }

    async fn persist(&self, value: &Arc<T>) -> Result<()> {
        if self.read_only {
            tracing::debug!(path = %self.path.display(), "read-only store, change kept in memory");
            return Ok(());
        }
        let value = value.clone();
        let path = self.path.clone();
        blocking(move || {
            let text = encode(&*value)?;
            write_atomic(&path, text.as_bytes(), true).map_err(|e| ConfigError::io(&path, e))
        })
        .await
    }

    fn publish(&self, value: Arc<T>) {
        self.current.store(value.clone());
        self.tx.send_replace(value);
    }
}

async fn blocking<R: Send + 'static>(f: impl FnOnce() -> Result<R> + Send + 'static) -> Result<R> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ConfigError::Task(e.to_string()))?
}

/// 序列化，并把 `version` 放在第一行
pub(crate) fn encode<T: Persist>(value: &T) -> Result<String> {
    let body = match serde_yaml_ng::to_value(value)? {
        Value::Mapping(m) => m,
        other => return Err(ConfigError::Invalid(format!("{} does not serialize to a mapping", kind_of(&other)))),
    };
    let mut out = Mapping::with_capacity(body.len() + 1);
    out.insert("version".into(), T::VERSION.into());
    out.extend(body.into_iter().filter(|(k, _)| k.as_str() != Some("version")));
    Ok(serde_yaml_ng::to_string(&out)?)
}

fn kind_of(value: &Value) -> &'static str {
    crate::yaml::kind(value)
}

fn decode<T: Persist>(path: &Path, text: &str) -> Result<Decoded<T>> {
    let parse_err = |message: String| ConfigError::Parse { path: path.to_owned(), message };
    let mut map = parse_mapping(text).map_err(|e| parse_err(e.to_string()))?;
    let version = match map.shift_remove("version") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v >= 1)
            .ok_or_else(|| parse_err(format!("invalid version: {v:?}")))?,
    };
    debug_assert_eq!(T::MIGRATIONS.len() as u32 + 1, T::VERSION);
    for from in version..T::VERSION {
        let migrate = T::MIGRATIONS[(from - 1) as usize];
        migrate(&mut map).map_err(|message| ConfigError::Migration { from, message })?;
    }
    let value = serde_yaml_ng::from_value(Value::Mapping(map)).map_err(|e| parse_err(e.to_string()))?;
    Ok(Decoded { value, version })
}

fn read_decode<T: Persist>(path: &Path) -> Result<Option<Decoded<T>>> {
    match fs::read_to_string(path) {
        Ok(text) => decode(path, &text).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ConfigError::io(path, e)),
    }
}

fn load_value<T: Persist>(path: &Path, report: &mut LoadReport) -> T {
    let main = read_decode::<T>(path);
    let decoded = match main {
        Ok(Some(d)) => {
            report.source = LoadSource::File;
            Some(d)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("{e}");
            report.errors.push(e.to_string());
            // 主文件坏了：试备份，然后把坏文件挪开，免得下次写入时把它复制成 .bak
            let backup = match read_decode::<T>(&backup_path(path)) {
                Ok(d) => d,
                Err(e) => {
                    report.errors.push(e.to_string());
                    None
                }
            };
            if backup.is_some() {
                report.source = LoadSource::Backup;
            }
            set_aside_broken(path, report);
            backup
        }
    };

    let Some(Decoded { value, version }) = decoded else {
        report.source = LoadSource::Default;
        let value = T::default();
        save_or_report(path, &value, report);
        return value;
    };

    if version > T::VERSION {
        report.newer_version = Some(version);
    } else if version < T::VERSION {
        report.migrated_from = Some(version);
        let keep = with_suffix(path, &format!(".v{version}.bak"));
        if let Err(e) = fs::copy(path, &keep) {
            report.errors.push(format!("{}: {e}", keep.display()));
        }
        save_or_report(path, &value, report);
    } else if report.source == LoadSource::Backup {
        save_or_report(path, &value, report);
    }
    value
}

fn set_aside_broken(path: &Path, report: &mut LoadReport) {
    let stamp = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S");
    let target = with_suffix(path, &format!(".broken-{stamp}"));
    match fs::rename(path, &target) {
        Ok(()) => report.broken.push(target),
        Err(e) => report.errors.push(format!("{}: {e}", target.display())),
    }
}

fn save_or_report<T: Persist>(path: &Path, value: &T, report: &mut LoadReport) {
    let result = encode(value).and_then(|text| {
        if let Some(parent) = path.parent() {
            crate::fs::create_private_dir(parent).map_err(|e| ConfigError::io(parent, e))?;
        }
        write_atomic(path, text.as_bytes(), false).map_err(|e| ConfigError::io(path, e))
    });
    if let Err(e) = result {
        tracing::warn!("{e}");
        report.errors.push(e.to_string());
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct Sample {
        port: u16,
        name: String,
        #[serde(flatten)]
        unknown: Mapping,
    }

    impl Default for Sample {
        fn default() -> Self {
            Self { port: 7897, name: "default".into(), unknown: Mapping::new() }
        }
    }

    impl Persist for Sample {
        const VERSION: u32 = 1;

        fn validate(&self) -> Result<(), String> {
            if self.port == 0 { Err("port must not be 0".into()) } else { Ok(()) }
        }
    }

    /// v1 的 `old-port` 在 v2 改名为 `port`
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct SampleV2 {
        port: u16,
    }

    impl Persist for SampleV2 {
        const VERSION: u32 = 2;
        const MIGRATIONS: &'static [Migration] = &[|m| {
            if let Some(v) = m.shift_remove("old-port") {
                m.insert("port".into(), v);
            }
            Ok(())
        }];
    }

    fn load<T: Persist>(path: &Path) -> (ConfigStore<T>, LoadReport) {
        ConfigStore::load(path)
    }

    #[tokio::test]
    async fn missing_file_writes_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        let (store, report) = load::<Sample>(&path);
        assert_eq!(report.source, LoadSource::Default);
        assert!(report.errors.is_empty());
        assert_eq!(store.get().port, 7897);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("version: 1\n"), "{text}");
    }

    #[tokio::test]
    async fn update_publish_and_revert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        fs::write(&path, "port: 1000\nfuture-key: [1, 2]\n").unwrap();
        let (store, report) = load::<Sample>(&path);
        assert_eq!(report.source, LoadSource::File);
        assert_eq!(store.get().name, "default");
        let mut rx = store.subscribe();

        let change = store.update(|s| s.port = 2000).await.unwrap();
        assert!(!change.is_noop());
        assert!(rx.has_changed().unwrap());
        assert_eq!(rx.borrow_and_update().port, 2000);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("port: 2000") && text.contains("future-key"), "unknown keys survive: {text}");
        assert!(fs::read_to_string(backup_path(&path)).unwrap().contains("port: 1000"));

        let noop = store.update(|s| s.port = 2000).await.unwrap();
        assert!(noop.is_noop());
        assert!(!rx.has_changed().unwrap());

        assert!(store.revert(&change).await.unwrap());
        assert_eq!(store.get().port, 1000);
        assert_eq!(rx.borrow_and_update().port, 1000);
        // 已经回滚过，再回滚不会生效
        assert!(!store.revert(&change).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_update_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = load::<Sample>(&dir.path().join("s.yaml"));
        let err = store.update(|s| s.port = 0).await.unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(_)));
        assert_eq!(store.get().port, 7897);

        let err = store.try_update(|_| Err::<(), _>(ConfigError::Invalid("nope".into()))).await.unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(m) if m == "nope"));
    }

    #[tokio::test]
    async fn broken_file_falls_back_to_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        fs::write(&path, "port: [broken").unwrap();
        fs::write(backup_path(&path), "port: 1234").unwrap();
        let (store, report) = load::<Sample>(&path);
        assert_eq!(report.source, LoadSource::Backup);
        assert_eq!(report.broken.len(), 1);
        assert_eq!(store.get().port, 1234);
        assert!(fs::read_to_string(&report.broken[0]).unwrap().contains("broken"));
        assert!(fs::read_to_string(&path).unwrap().contains("port: 1234"));
    }

    #[tokio::test]
    async fn both_broken_uses_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        fs::write(&path, "port: not-a-number").unwrap();
        fs::write(backup_path(&path), ": : :").unwrap();
        let (store, report) = load::<Sample>(&path);
        assert_eq!(report.source, LoadSource::Default);
        assert_eq!(report.errors.len(), 2);
        assert_eq!(store.get().port, 7897);
    }

    #[tokio::test]
    async fn migration_and_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.yaml");
        fs::write(&path, "old-port: 4321\n").unwrap();
        let (store, report) = load::<SampleV2>(&path);
        assert_eq!(report.migrated_from, Some(1));
        assert_eq!(store.get().port, 4321);
        assert!(with_suffix(&path, ".v1.bak").exists());
        assert!(fs::read_to_string(&path).unwrap().starts_with("version: 2\n"));

        fs::write(&path, "version: 9\nport: 1\n").unwrap();
        let (store, report) = load::<SampleV2>(&path);
        assert_eq!(report.newer_version, Some(9));
        assert!(store.is_read_only());
        store.update(|s| s.port = 2).await.unwrap();
        assert_eq!(store.get().port, 2);
        assert!(fs::read_to_string(&path).unwrap().contains("version: 9"), "read-only store must not write");
    }

    #[tokio::test]
    async fn reload_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        let (store, _) = load::<Sample>(&path);
        fs::write(&path, "version: 1\nport: 555\n").unwrap();
        let change = store.reload().await.unwrap();
        assert_eq!(change.new.port, 555);
        fs::write(&path, "port: [").unwrap();
        assert!(store.reload().await.is_err());
        assert_eq!(store.get().port, 555);
    }
}
