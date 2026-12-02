//! 增强管道的黄金样本测试。每个用例是 `tests/golden/<case>/` 下的一组文件：
//!
//! - `profile.yaml`：当前订阅（uid `R1`，名称 `Demo`）；没有这个文件表示没有选择订阅
//! - `chain/{merge.yaml, script.js, rules.yaml, proxies.yaml, groups.yaml}`：订阅绑定的增强项，
//!   uid 分别是 `m1`、`s1`、`r1`、`p1`、`g1`
//! - `global/{Merge.yaml, Script.js}`：全局增强项
//! - `base.yaml`、`settings.yaml`、`dns.yaml`：缺省时分别为空 Mapping、默认设置、默认 DNS
//! - `expected.yaml`、`expected-logs.json`：期望的配置和其余输出
//!
//! 设置环境变量 `CG_GOLDEN_BLESS=1`（或运行 `cargo xtask golden --bless`）时用实际输出覆盖期望文件。
//! 所有样本均为本项目自行编写。

use std::fs;
use std::path::{Path, PathBuf};

use cg_config::enhance::{
    ChainItem, DnsOverrideState, EnhanceInput, GlobalChain, LoadedProfile, LocalController, ProfileChain, ScriptLimits,
    enhance,
};
use cg_config::yaml::parse_mapping;
use cg_config::{AppSettings, DnsConfig};
use serde_json::json;

fn read(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name)).ok()
}

fn item(dir: &Path, name: &str, uid: &str) -> Option<ChainItem> {
    read(dir, name).map(|text| ChainItem { uid: uid.into(), text })
}

fn yaml_file<T: serde::de::DeserializeOwned + Default>(dir: &Path, name: &str) -> T {
    read(dir, name).map(|t| serde_yaml_ng::from_str(&t).unwrap_or_else(|e| panic!("{name}: {e}"))).unwrap_or_default()
}

/// 返回 (expected.yaml, expected-logs.json) 的实际内容
fn run_case(dir: &Path) -> (String, String) {
    let profile = read(dir, "profile.yaml").map(|text| LoadedProfile {
        uid: "R1".into(),
        name: "Demo".into(),
        config: parse_mapping(&text).expect("profile.yaml"),
    });
    let base = read(dir, "base.yaml").map(|t| parse_mapping(&t).expect("base.yaml")).unwrap_or_default();
    let settings: AppSettings = yaml_file(dir, "settings.yaml");
    let dns: DnsConfig = yaml_file(dir, "dns.yaml");
    let controller = LocalController::Unix("/run/cg/mihomo.sock".into());

    let out = enhance(EnhanceInput {
        profile,
        chain: ProfileChain {
            merge: item(dir, "chain/merge.yaml", "m1"),
            script: item(dir, "chain/script.js", "s1"),
            rules: item(dir, "chain/rules.yaml", "r1"),
            proxies: item(dir, "chain/proxies.yaml", "p1"),
            groups: item(dir, "chain/groups.yaml", "g1"),
        },
        global: GlobalChain {
            merge: item(dir, "global/Merge.yaml", "Merge"),
            script: item(dir, "global/Script.js", "Script"),
        },
        base: &base,
        settings: &settings,
        dns: &dns,
        controller: &controller,
        script_limits: ScriptLimits::default(),
    });

    let dns_override = match &out.dns_override {
        DnsOverrideState::Disabled => json!("disabled"),
        DnsOverrideState::Applied => json!("applied"),
        DnsOverrideState::NeedsConfirmation { fingerprint, previously_confirmed } => json!({
            "needs-confirmation": { "fingerprint": fingerprint, "previously-confirmed": previously_confirmed }
        }),
    };
    let meta = json!({
        "dns-override": dns_override,
        "exists-keys": out.exists_keys,
        "discarded-keys": out.discarded_keys,
        "warnings": out.warnings,
        "chain-logs": out.chain_logs,
    });
    let yaml = serde_yaml_ng::to_string(&out.config).unwrap();
    (yaml, serde_json::to_string_pretty(&meta).unwrap() + "\n")
}

#[test]
fn golden() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let bless = std::env::var_os("CG_GOLDEN_BLESS").is_some_and(|v| v == "1");
    let mut cases: Vec<PathBuf> =
        fs::read_dir(&root).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
    cases.sort();
    assert!(!cases.is_empty(), "no cases under {}", root.display());

    let mut failures = Vec::new();
    for case in &cases {
        let name = case.file_name().unwrap().to_string_lossy();
        let (yaml, meta) = run_case(case);
        for (file, actual) in [("expected.yaml", &yaml), ("expected-logs.json", &meta)] {
            let path = case.join(file);
            if bless {
                fs::write(&path, actual).unwrap();
                continue;
            }
            match fs::read_to_string(&path) {
                // 检出时可能被转换成 CRLF
                Ok(expected) if expected.replace("\r\n", "\n") == *actual => {}
                Ok(expected) => {
                    failures.push(format!("{name}/{file} differs\n--- expected\n{expected}\n--- actual\n{actual}"));
                }
                Err(_) => failures.push(format!("{name}/{file} is missing; run with CG_GOLDEN_BLESS=1")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
