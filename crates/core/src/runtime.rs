//! 运行时配置的生成（docs/04-config.md §6.5）：读取订阅和增强项文件，调用增强管道，序列化成 YAML。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use cm_config::enhance::{
    ChainItem, ChainLog, ChainLogLevel, DnsOverrideState, EnhanceInput, GlobalChain, LoadedProfile, LocalController,
    ProfileChain, ScriptLimits, ScriptTrial,
};
use cm_config::profile::{GLOBAL_MERGE, GLOBAL_SCRIPT};
use cm_config::{AppPaths, AppSettings, ClashBase, DnsConfig, ProfileKind, Profiles, Uid, enhance, yaml};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, ErrorKind, Result};

pub mod service;

/// 一份生成好的运行时配置。`config` 与 `yaml` 内容一致。
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeConfig {
    pub yaml: String,
    pub config: Mapping,
    pub exists_keys: BTreeSet<String>,
    pub chain_logs: BTreeMap<Uid, Vec<ChainLog>>,
    pub discarded_keys: Vec<String>,
    pub warnings: Vec<String>,
    pub dns_override: DnsOverrideState,
    pub profile_uid: Option<Uid>,
    pub generated_at: SystemTime,
    /// `sha256(yaml)` 的十六进制
    pub fingerprint: String,
    /// 设置开启了 TUN，但当前没有权限（未提权且服务不可用），生成时关掉了
    pub tun_forced_off: bool,
}

impl RuntimeConfig {
    /// 订阅下载走内核代理时使用的端口：优先 mixed-port，其次 http 端口
    pub fn proxy_port(&self) -> Option<u16> {
        ["mixed-port", "port"]
            .iter()
            .filter_map(|key| self.config.get(*key).and_then(Value::as_u64))
            .find_map(|p| u16::try_from(p).ok().filter(|p| *p != 0))
    }

    pub fn mode(&self) -> &str {
        yaml::str_of(&self.config, "mode").unwrap_or("rule")
    }
}

/// 生成所需的全部输入，都是快照
#[derive(Clone)]
pub struct GenerateInput {
    pub settings: Arc<AppSettings>,
    pub base: Arc<ClashBase>,
    pub dns: Arc<DnsConfig>,
    /// 可以与 store 中的不同，例如切换订阅时先用新的 `current` 生成和校验，成功后才保存
    pub profiles: Arc<Profiles>,
    pub controller: LocalController,
    pub tun_capable: bool,
    /// uid → 尚未写盘的文件内容，用于编辑器“保存前校验”
    pub texts: HashMap<Uid, String>,
}

#[derive(Clone, Debug)]
pub struct Generator {
    paths: AppPaths,
}

impl Generator {
    pub fn new(paths: AppPaths) -> Self {
        Self { paths }
    }

    pub(crate) fn mihomo_home(&self) -> std::path::PathBuf {
        self.paths.mihomo_home()
    }

    /// 在阻塞线程池中执行：订阅可能有上万条规则，脚本也可能运行数秒
    pub async fn generate(&self, input: GenerateInput) -> Result<RuntimeConfig> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || generate_blocking(&paths, &input)).await?
    }

    /// 试运行当前订阅增强链中的脚本 `uid`，代码放在 `input.texts` 里。`uid` 不在增强链中时返回 None。
    pub async fn try_script(&self, input: GenerateInput, uid: Uid) -> Result<Option<ScriptTrial>> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || {
            let loaded = Loaded::read(&paths, &input)?;
            Ok(loaded.enhance_with(&input, |enhance_input| enhance::try_script(enhance_input, &uid)))
        })
        .await?
    }
}

/// 读好的订阅和增强项
struct Loaded {
    profile: Option<LoadedProfile>,
    chain: ProfileChain,
    global: GlobalChain,
    /// 读取增强项文件失败等，记在对应增强项的日志里
    logs: BTreeMap<Uid, Vec<ChainLog>>,
    /// 设置开启了 TUN、但没有权限时，关掉 TUN 的设置
    settings: Option<AppSettings>,
}

impl Loaded {
    fn read(paths: &AppPaths, input: &GenerateInput) -> Result<Self> {
        let mut logs: BTreeMap<Uid, Vec<ChainLog>> = BTreeMap::new();
        let mut read_item = |uid: &Uid, expected: &ProfileKind| -> Option<ChainItem> {
            let mut fail = |message: String| {
                logs.entry(uid.clone()).or_default().push(ChainLog { level: ChainLogLevel::Error, message });
                None
            };
            let Some(item) = input.profiles.find(uid) else { return fail(format!("skipped: {uid} does not exist")) };
            if item.kind != *expected {
                return fail(format!(
                    "skipped: {uid} is a {} item, expected {}",
                    item.kind.as_str(),
                    expected.as_str()
                ));
            }
            match read_text(paths, input, uid, &item.file) {
                Ok(text) => Some(ChainItem { uid: uid.clone(), text }),
                Err(e) => fail(format!("skipped: cannot read {}: {e}", item.file)),
            }
        };

        let mut profile = None;
        let mut chain = ProfileChain::default();
        if let Some(item) = input.profiles.current_item() {
            let text = read_text(paths, input, &item.uid, &item.file).map_err(|e| {
                CoreError::with_source(
                    ErrorKind::ProfileInvalid,
                    format!("cannot read profile {} ({}): {e}", item.name, item.file),
                    e,
                )
            })?;
            let config = yaml::parse_mapping(&text).map_err(|e| {
                CoreError::new(ErrorKind::ProfileInvalid, format!("profile {} is not valid YAML: {e}", item.name))
            })?;
            profile = Some(LoadedProfile { uid: item.uid.clone(), name: item.name.clone(), config });
            chain.proxy_chain = item.proxy_chain.clone();
            chain.proxy_pool = item.proxy_pool.clone();
            for (kind, uid) in item.option.chain() {
                let loaded = read_item(uid, &kind);
                let slot = match kind {
                    ProfileKind::Merge => &mut chain.merge,
                    ProfileKind::Script => &mut chain.script,
                    ProfileKind::Rules => &mut chain.rules,
                    ProfileKind::Proxies => &mut chain.proxies,
                    ProfileKind::Groups => &mut chain.groups,
                    _ => continue,
                };
                *slot = loaded;
            }
        }
        let mut global = GlobalChain::default();
        for (uid, kind, slot) in [
            (GLOBAL_MERGE, ProfileKind::Merge, &mut global.merge),
            (GLOBAL_SCRIPT, ProfileKind::Script, &mut global.script),
        ] {
            if input.profiles.find(uid).is_some() {
                *slot = read_item(&Uid::from(uid), &kind);
            }
        }

        let settings = (input.settings.tun.enable && !input.tun_capable).then(|| {
            let mut s = AppSettings::clone(&input.settings);
            s.tun.enable = false;
            s
        });
        Ok(Self { profile, chain, global, logs, settings })
    }

    fn enhance_with<T>(self, input: &GenerateInput, f: impl FnOnce(EnhanceInput<'_>) -> T) -> T {
        f(EnhanceInput {
            profile: self.profile,
            chain: self.chain,
            global: self.global,
            base: &input.base.0,
            settings: self.settings.as_ref().unwrap_or(&input.settings),
            dns: &input.dns,
            controller: &input.controller,
            script_limits: ScriptLimits::default(),
        })
    }
}

fn generate_blocking(paths: &AppPaths, input: &GenerateInput) -> Result<RuntimeConfig> {
    let mut loaded = Loaded::read(paths, input)?;
    let extra_logs = std::mem::take(&mut loaded.logs);
    let tun_forced_off = loaded.settings.is_some();
    let profile_uid = loaded.profile.as_ref().map(|p| p.uid.clone());
    let out = loaded.enhance_with(input, enhance);

    let mut chain_logs = out.chain_logs;
    for (uid, logs) in extra_logs {
        chain_logs.entry(uid).or_default().extend(logs);
    }
    let yaml = serde_yaml_ng::to_string(&out.config)
        .map_err(|e| CoreError::internal(format!("cannot serialize the runtime config: {e}")))?;
    let fingerprint = hex::encode(Sha256::digest(yaml.as_bytes()));
    Ok(RuntimeConfig {
        yaml,
        config: out.config,
        exists_keys: out.exists_keys,
        chain_logs,
        discarded_keys: out.discarded_keys,
        warnings: out.warnings,
        dns_override: out.dns_override,
        profile_uid,
        generated_at: SystemTime::now(),
        fingerprint,
        tun_forced_off,
    })
}

fn read_text(paths: &AppPaths, input: &GenerateInput, uid: &Uid, file: &str) -> io::Result<String> {
    if let Some(text) = input.texts.get(uid) {
        return Ok(text.clone());
    }
    std::fs::read_to_string(paths.profile_file(file))
}

#[cfg(test)]
mod tests {
    use cm_config::ProfileItem;

    use super::*;

    fn setup() -> (tempfile::TempDir, AppPaths, Profiles) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::at(tmp.path());
        paths.ensure().unwrap();
        let mut profiles = Profiles::default();
        for item in profiles.ensure_globals() {
            std::fs::write(paths.profile_file(&item.file), item.kind.template()).unwrap();
        }
        (tmp, paths, profiles)
    }

    fn input(profiles: Profiles) -> GenerateInput {
        GenerateInput {
            settings: Arc::default(),
            base: Arc::default(),
            dns: Arc::default(),
            profiles: Arc::new(profiles),
            controller: LocalController::Unix("/run/cg/mihomo.sock".into()),
            tun_capable: false,
            texts: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn generates_with_chain_and_overrides() {
        let (_tmp, paths, mut profiles) = setup();
        let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "Demo"));
        let main = added[0].clone();
        std::fs::write(paths.profile_file(&main.file), "proxies: []\nrules: [MATCH,DIRECT]\n").unwrap();
        // 只创建 merge 的文件，其余增强项文件缺失
        let merge_uid = main.option.merge.clone().unwrap();
        let merge = profiles.find(&merge_uid).unwrap().clone();
        std::fs::write(paths.profile_file(&merge.file), "custom-key: 1\n").unwrap();
        profiles.current = Some(main.uid.clone());

        let generator = Generator::new(paths.clone());
        let mut inp = input(profiles.clone());
        let rc = generator.generate(inp.clone()).await.unwrap();
        assert_eq!(rc.profile_uid.as_ref(), Some(&main.uid));
        assert_eq!(rc.config["custom-key"], Value::from(1));
        assert_eq!(rc.config["external-controller-unix"], Value::from("/run/cg/mihomo.sock"));
        let script_uid = main.option.script.clone().unwrap();
        assert_eq!(rc.chain_logs[&script_uid][0].level, ChainLogLevel::Error);
        assert_eq!(rc.fingerprint.len(), 64);
        assert_eq!(rc.proxy_port(), Some(7897));

        inp.texts.insert(merge_uid, "custom-key: 2\n".into());
        inp.settings = Arc::new({
            let mut s = AppSettings::default();
            s.tun.enable = true;
            s
        });
        let rc2 = generator.generate(inp).await.unwrap();
        assert_eq!(rc2.config["custom-key"], Value::from(2));
        assert!(rc2.tun_forced_off);
        assert_eq!(rc2.config["tun"]["enable"], Value::from(false));
        assert_ne!(rc.fingerprint, rc2.fingerprint);
    }

    #[tokio::test]
    async fn broken_profile_is_an_error() {
        let (_tmp, paths, mut profiles) = setup();
        let added = profiles.add_with_companions(ProfileItem::new(ProfileKind::Local, "Broken"));
        profiles.current = Some(added[0].uid.clone());
        let generator = Generator::new(paths.clone());
        let e = generator.generate(input(profiles.clone())).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ProfileInvalid);

        std::fs::write(paths.profile_file(&added[0].file), "a: [").unwrap();
        let e = generator.generate(input(profiles)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::ProfileInvalid);

        // 没有订阅时也能生成
        let rc = generator.generate(input(Profiles::default())).await.unwrap();
        assert_eq!(rc.profile_uid, None);
    }
}
