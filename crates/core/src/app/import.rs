//! 从 Clash Verge Rev 导入（docs/04-config.md §8.2）。
//!
//! 先把本应用的数据复制到 `backups/` 下，备份失败时什么也不改；之后订阅、DNS、基础配置、主题、设置、
//! 快捷键、图标分开生效，一部分失败只记在报告里，不影响其他部分。

use std::collections::BTreeSet;
use std::fs::Metadata;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cm_config::cvr::{self, Current, Note, Part, Plan, ProfilesPlan, Report};
use cm_config::fs::{create_private_dir, with_suffix, write_atomic};
use cm_config::{AppPaths, Profiles};

use super::AppCore;
use crate::error::{CoreError, Result};
use crate::runtime::service::{Candidate, held_ports};
use crate::settings::Timing;
use crate::task::CoreTask;

/// 把 CVR 的按键写法转成本应用的写法，无法识别时返回 None
pub type HotkeyNormalizer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// 复制的单个图标文件的大小上限
const MAX_ICON_BYTES: u64 = 4 << 20;

impl AppCore {
    /// 导入 CVR 数据目录中的订阅和设置，绝不修改 CVR 的目录。
    /// 只有目录不对、备份失败时返回错误；其他问题记在报告里。
    pub fn import_cvr(&self, dir: PathBuf, hotkey: HotkeyNormalizer) -> CoreTask<Report> {
        let this = self.clone();
        CoreTask::spawn(&self.inner.rt, async move { this.import(dir, hotkey).await })
    }

    async fn import(&self, dir: PathBuf, hotkey: HotkeyNormalizer) -> Result<Report> {
        let inner = &self.inner;
        let stores = &inner.stores;
        let (settings, base, dns, profiles) =
            (stores.settings.get(), stores.base.get(), stores.dns.get(), stores.profiles.get());
        let held = self.held_ports();
        let icons = dir.join("icons");
        let plan = tokio::task::spawn_blocking(move || -> Result<Plan> {
            let source = cvr::read(&dir)?;
            let current = Current { settings: &settings, base: &base, dns: &dns, profiles: &profiles };
            // 本应用的内核占着的端口导入后仍归它用
            let port_free = |port| held.contains(&port) || can_bind(port);
            Ok(cvr::plan(&source, current, &port_free, &*hotkey))
        })
        .await??;

        let paths = inner.paths.clone();
        let backup = tokio::task::spawn_blocking(move || backup(&paths))
            .await?
            .map_err(|e| CoreError::from(e).context("backing up the data before importing"))?;
        tracing::info!(dir = %backup.display(), "data backed up before importing from Clash Verge Rev");
        let Plan { settings, hotkeys, theme, base, dns, profiles, mut report } = plan;
        report.notes.push(Note::BackedUp(backup));

        if let Some(plan) = profiles {
            self.import_profiles(plan, &mut report).await;
        }
        let service = &inner.settings;
        if let Some(dns) = dns {
            let result = service.update_dns(Timing::Immediate, move |d| *d = dns).await;
            report.dns = record(&mut report, Part::Dns, result);
        }
        if let Some(base) = base {
            let result = service.update_base(Timing::Immediate, move |b| *b = base.0).await;
            report.base = record(&mut report, Part::Base, result);
        }
        // 先写主题文件，设置中才能选上它的主题
        let theme_written = match theme {
            Some(theme) => {
                let path = inner.paths.themes_dir().join(cvr::THEME_FILE);
                let result = tokio::task::spawn_blocking(move || write_theme(&path, &theme)).await?;
                record(&mut report, Part::Theme, result.map_err(CoreError::from))
            }
            None => true,
        };
        if let Some(planned) = settings {
            // 内核部分可能要重启内核，失败时不连累其他设置
            let core = planned.core.clone();
            let result = service
                .update_settings(Timing::Immediate, move |s| {
                    let (core, hotkeys) = (s.core.clone(), s.hotkeys.clone());
                    let themes = (s.general.light_theme.clone(), s.general.dark_theme.clone());
                    *s = planned;
                    s.core = core;
                    s.hotkeys = hotkeys;
                    if !theme_written {
                        (s.general.light_theme, s.general.dark_theme) = themes;
                    }
                })
                .await;
            record(&mut report, Part::Settings, result);
            let result = service.update_settings(Timing::Immediate, move |s| s.core = core).await;
            record(&mut report, Part::Core, result);
        }
        if let Some(hotkeys) = hotkeys {
            let result = service.update_settings(Timing::Immediate, move |s| s.hotkeys = hotkeys).await;
            record(&mut report, Part::Hotkeys, result);
        }

        let to = inner.paths.icons_dir();
        let result = tokio::task::spawn_blocking(move || copy_icons(&icons, &to)).await?;
        record(&mut report, Part::Icons, result.map_err(CoreError::from));

        tracing::info!(
            profiles = report.profiles.len(),
            enhancements = report.enhancements,
            settings = report.settings,
            notes = report.notes.len(),
            "imported from Clash Verge Rev"
        );
        Ok(report)
    }

    /// 先写文件再加入列表，然后切换到 CVR 的当前订阅（没有时重新应用本应用的当前订阅，
    /// 它的文件可能刚被替换）
    async fn import_profiles(&self, plan: ProfilesPlan, report: &mut Report) {
        let inner = &self.inner;
        let (paths, files) = (inner.paths.clone(), plan.files.clone());
        let (created, written) = tokio::task::spawn_blocking(move || write_files(&paths, &files))
            .await
            .unwrap_or_else(|e| (Vec::new(), Err(e.into())));
        let result = match written {
            Ok(()) => inner.stores.profiles.update(|p| plan.merge_into(p)).await.map(drop).map_err(CoreError::from),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            // 被覆盖的文件只能从备份中找回
            let _ =
                tokio::task::spawn_blocking(move || created.iter().for_each(|p| drop(std::fs::remove_file(p)))).await;
            report.profiles.clear();
            report.enhancements = 0;
            report.replaced.clear();
            report.notes.push(Note::Failed { part: Part::Profiles, error: e.to_string() });
            return;
        }

        let profiles = inner.stores.profiles.get();
        let Some(target) = plan.current.or_else(|| profiles.current.clone()) else { return };
        let mut candidate = Profiles::clone(&profiles);
        candidate.current = Some(target.clone());
        let store = &inner.stores.profiles;
        let commit = || async {
            store.update(|p| p.current = Some(target.clone())).await?;
            Ok(())
        };
        let candidate = Candidate { profiles: Some(Arc::new(candidate)), ..Default::default() };
        if let Err(e) = inner.runtime.apply_candidate(candidate, commit).await {
            tracing::warn!("cannot apply the imported profile: {e}");
            report.notes.push(Note::ActivateFailed(e.to_string()));
        }
    }

    /// 内核在运行时它监听的端口
    fn held_ports(&self) -> BTreeSet<u16> {
        let inner = &self.inner;
        if !inner.core.state().core.is_running() {
            return BTreeSet::new();
        }
        inner.runtime.current().map(|c| held_ports(&c.config)).unwrap_or_default()
    }
}

/// 失败时记一条 note；返回是否成功
fn record(report: &mut Report, part: Part, result: Result<impl Sized>) -> bool {
    match result {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(?part, "cannot import from Clash Verge Rev: {e}");
            report.notes.push(Note::Failed { part, error: e.to_string() });
            false
        }
    }
}

/// 回环地址和所有地址都能监听。CVR 的内核通常只监听其中一个
fn can_bind(port: u16) -> bool {
    [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED].into_iter().all(|host| TcpListener::bind((host, port)).is_ok())
}

/// 把导入会改动的文件复制到 `backups/cvr-import-<时间>/`
fn backup(paths: &AppPaths) -> io::Result<PathBuf> {
    let stamp = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S");
    let base = paths.backups_dir().join(format!("cvr-import-{stamp}"));
    let dir = (0..)
        .map(|n| if n == 0 { base.clone() } else { with_suffix(&base, &format!("-{n}")) })
        .find(|dir| !dir.exists())
        .expect("unbounded");
    let profiles = dir.join("profiles");
    create_private_dir(&profiles)?;
    for file in [paths.settings_file(), paths.clash_base_file(), paths.dns_file(), paths.profiles_file()] {
        if let Some(name) = file.file_name() {
            copy_file(&file, &dir.join(name))?;
        }
    }
    copy_files(&paths.profiles_dir(), &profiles, |_, _| true)?;
    copy_file(&paths.themes_dir().join(cvr::THEME_FILE), &dir.join(cvr::THEME_FILE))?;
    Ok(dir)
}

/// 不存在时跳过。std 的 copy 保留原文件的权限
fn copy_file(from: &Path, to: &Path) -> io::Result<bool> {
    match std::fs::copy(from, to) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// 复制目录下（不含子目录）通过 `filter(源文件信息, 目标路径)` 的普通文件，返回复制的数量。
/// 目录不存在时什么也不做
fn copy_files(from: &Path, to: &Path, filter: impl Fn(&Metadata, &Path) -> bool) -> io::Result<usize> {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut copied = 0;
    for entry in entries {
        let entry = entry?;
        // 不跟随符号链接
        let meta = entry.metadata()?;
        let target = to.join(entry.file_name());
        if meta.is_file() && filter(&meta, &target) && copy_file(&entry.path(), &target)? {
            copied += 1;
        }
    }
    Ok(copied)
}

/// CVR 的自定义托盘图标，已有的同名文件不覆盖
fn copy_icons(from: &Path, to: &Path) -> io::Result<usize> {
    if !from.is_dir() {
        return Ok(0);
    }
    create_private_dir(to)?;
    copy_files(from, to, |meta, target| meta.len() <= MAX_ICON_BYTES && !target.exists())
}

fn write_theme(path: &Path, theme: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    write_atomic(path, theme.as_bytes(), false)
}

/// 写入订阅和增强项文件，返回新建的文件（失败时要删掉）和结果
fn write_files(paths: &AppPaths, files: &[(String, String)]) -> (Vec<PathBuf>, Result<()>) {
    let mut created = Vec::new();
    for (file, text) in files {
        let path = paths.profile_file(file);
        let existed = path.exists();
        if let Err(e) = write_atomic(&path, text.as_bytes(), false) {
            return (created, Err(CoreError::from(e).context(format!("writing {file}"))));
        }
        if !existed {
            created.push(path);
        }
    }
    (created, Ok(()))
}
