//! 服务模式下的路径改写（docs/04-config.md §6.4）：把运行时配置引用的本地文件收进 [`RuntimeBundle`]，
//! 并把路径改成服务工作目录内的相对路径。服务侧 `SAFE_PATHS` 为空，只能访问工作目录里的文件。

use std::collections::HashSet;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use cg_config::yaml;
use cg_service_ipc::bundle::{self as rules, BundleError, MAX_BUNDLE};
use cg_service_ipc::{BundleFile, RuntimeBundle};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, ErrorKind, Result};

/// http provider 的现有缓存不超过这个大小时一并带上，避免切换模式后重新下载
const MAX_SEED: u64 = 4 << 20;
/// 证书、私钥这类可选文件的上限
const MAX_AUX: u64 = 1 << 20;

#[derive(Debug)]
pub struct Bundle {
    pub bundle: RuntimeBundle,
    /// 可选文件读取失败等，不影响启动
    pub warnings: Vec<String>,
}

/// `home` 是 Sidecar 模式的 mihomo 工作目录，配置里的相对路径按它解析。读文件，应在 `spawn_blocking` 中调用
pub fn build(config: &Mapping, home: &Path) -> Result<Bundle> {
    let home = home
        .canonicalize()
        .map_err(|e| CoreError::with_source(ErrorKind::Io, format!("{}: {e}", home.display()), e))?;
    let mut builder = Builder { home, files: Vec::new(), paths: HashSet::new(), warnings: Vec::new() };
    let mut config = config.clone();

    // 控制器地址由服务用命令行参数指定
    config.remove("external-controller-unix");
    config.remove("external-controller-pipe");
    if config.contains_key("external-ui") {
        config.insert("external-ui".into(), "ui".into());
    }
    for (key, kind) in [("proxy-providers", "proxy"), ("rule-providers", "rule")] {
        if let Some(Value::Mapping(providers)) = config.get_mut(key) {
            for (name, provider) in providers.iter_mut() {
                if let (Some(name), Value::Mapping(provider)) = (scalar(name), provider) {
                    builder.provider(key, kind, &name, provider)?;
                }
            }
        }
    }
    if let Some(Value::Sequence(proxies)) = config.get_mut("proxies") {
        for proxy in proxies.iter_mut().filter_map(Value::as_mapping_mut) {
            let keys: &[&str] = match yaml::str_of(proxy, "type") {
                // 这两种的 private-key 是密钥本身
                Some("wireguard" | "masque") => &[],
                Some("ssh") => &["private-key"],
                _ => &["certificate", "private-key", "ca"],
            };
            let field = format!("proxies.{}", yaml::str_of(proxy, "name").unwrap_or("?"));
            builder.aux_files(&field, proxy, keys);
        }
    }
    if let Some(Value::Sequence(listeners)) = config.get_mut("listeners") {
        for listener in listeners.iter_mut().filter_map(Value::as_mapping_mut) {
            let field = format!("listeners.{}", yaml::str_of(listener, "name").unwrap_or("?"));
            builder.aux_files(&field, listener, &["certificate", "private-key"]);
        }
    }
    if let Some(Value::Mapping(tls)) = config.get_mut("tls") {
        builder.aux_files("tls", tls, &["certificate", "private-key"]);
    }

    let yaml = serde_yaml_ng::to_string(&config)
        .map_err(|e| CoreError::internal(format!("cannot serialize the runtime config: {e}")))?;
    let bundle = RuntimeBundle { config_yaml: yaml.into_bytes(), files: builder.files };
    rules::validate(&bundle).map_err(|e| match e {
        BundleError::TooLarge { size } => CoreError::new(ErrorKind::ServiceBundle, too_large(&bundle, size)),
        e => CoreError::with_source(ErrorKind::ServiceBundle, e.to_string(), e),
    })?;
    Ok(Bundle { bundle, warnings: builder.warnings })
}

struct Builder {
    home: PathBuf,
    files: Vec<BundleFile>,
    paths: HashSet<String>,
    warnings: Vec<String>,
}

impl Builder {
    fn provider(&mut self, section: &str, kind: &str, name: &str, provider: &mut Mapping) -> Result<()> {
        let Some(path) = yaml::str_of(provider, "path").filter(|p| !p.is_empty()).map(str::to_owned) else {
            // http provider 没有 path 时 mihomo 自己在工作目录里选位置
            return Ok(());
        };
        let target = format!("providers/{}{}", short_hash(format!("{kind}:{name}").as_bytes()), extension(&path));
        match yaml::str_of(provider, "type") {
            Some("file") => {
                let content = self.read(&path, MAX_BUNDLE).map_err(|e| {
                    CoreError::with_source(ErrorKind::ServiceBundle, format!("{section}.{name}.path: {e}"), e)
                })?;
                self.push(target.clone(), content, false);
            }
            Some("http") => {
                if let Ok(content) = self.read(&path, MAX_SEED) {
                    self.push(target.clone(), content, true);
                }
            }
            _ => return Ok(()),
        }
        provider.insert("path".into(), target.into());
        Ok(())
    }

    /// 值是路径时（不是 PEM 内容）读入 `files/`；失败只记警告，路径保持不变
    fn aux_files(&mut self, field: &str, map: &mut Mapping, keys: &[&str]) {
        for key in keys {
            let Some(path) = yaml::str_of(map, key).filter(|v| is_path(v)).map(str::to_owned) else { continue };
            match self.read(&path, MAX_AUX) {
                Ok(content) => {
                    let target = format!("files/{}{}", short_hash(&content), extension(&path));
                    self.push(target.clone(), content, false);
                    map.insert((*key).into(), target.into());
                }
                Err(e) => self.warnings.push(format!("{field}.{key}: {e}")),
            }
        }
    }

    /// 相对路径按工作目录解析；解析符号链接后必须仍在工作目录内
    fn read(&self, path: &str, limit: u64) -> io::Result<Vec<u8>> {
        let resolved = self.home.join(path).canonicalize()?;
        if !resolved.starts_with(&self.home) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the file is outside the mihomo directory"));
        }
        // 先看类型再打开：打开 FIFO 会一直阻塞
        let meta = std::fs::metadata(&resolved)?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        if meta.len() > limit {
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, format!("the file is over {limit} bytes")));
        }
        let mut content = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(&resolved)?.take(limit + 1).read_to_end(&mut content)?;
        if content.len() as u64 > limit {
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, format!("the file is over {limit} bytes")));
        }
        Ok(content)
    }

    fn push(&mut self, path: String, content: Vec<u8>, seed: bool) {
        // 内容哈希相同的证书只带一份
        if self.paths.insert(path.to_lowercase()) {
            self.files.push(BundleFile { path, content, seed });
        }
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// PEM 内容一定带 `-----BEGIN` 或换行
fn is_path(value: &str) -> bool {
    !value.is_empty() && !value.contains("-----BEGIN") && !value.contains('\n')
}

/// 保留原来的扩展名，不改变文件的含义
fn extension(path: &str) -> String {
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some(ext) if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) => {
            format!(".{ext}")
        }
        _ => String::new(),
    }
}

fn short_hash(data: &[u8]) -> String {
    hex::encode(&Sha256::digest(data)[..8])
}

fn too_large(bundle: &RuntimeBundle, size: u64) -> String {
    let mut files: Vec<(&str, usize)> = bundle.files.iter().map(|f| (f.path.as_str(), f.content.len())).collect();
    files.push(("config.yaml", bundle.config_yaml.len()));
    files.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    let largest: Vec<String> =
        files.iter().take(3).map(|(path, len)| format!("{path} ({})", mib(*len as u64))).collect();
    format!(
        "the configuration and its files take {}, over the {} limit of the service; largest: {}",
        mib(size),
        mib(MAX_BUNDLE),
        largest.join(", ")
    )
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1 << 20) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Mapping {
        yaml::parse_mapping(text).unwrap()
    }

    fn file<'a>(bundle: &'a Bundle, path: &str) -> &'a BundleFile {
        bundle.bundle.files.iter().find(|f| f.path == path).unwrap_or_else(|| panic!("{path} is not in the bundle"))
    }

    fn rewritten(bundle: &Bundle) -> Mapping {
        parse(std::str::from_utf8(&bundle.bundle.config_yaml).unwrap())
    }

    #[test]
    fn rewrites_provider_paths() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("profiles")).unwrap();
        std::fs::write(home.join("profiles/nodes.yaml"), "proxies: []").unwrap();
        std::fs::create_dir_all(home.join("cache")).unwrap();
        std::fs::write(home.join("cache/ads.mrs"), [1, 2, 3]).unwrap();
        let config = parse(
            "external-controller-unix: /run/user/1000/clash-master/mihomo.sock\n\
             external-ui: /home/u/ui\n\
             proxy-providers:\n  local:\n    type: file\n    path: profiles/nodes.yaml\n  \
             remote:\n    type: http\n    url: https://example.com/sub\n    path: ./remote.yaml\n  \
             nopath:\n    type: http\n    url: https://example.com/sub2\n\
             rule-providers:\n  ads:\n    type: http\n    behavior: domain\n    format: mrs\n    \
             url: https://example.com/ads.mrs\n    path: cache/ads.mrs\n  \
             inline:\n    type: inline\n    behavior: domain\n    payload: [example.com]\n",
        );
        let bundle = build(&config, home).unwrap();
        let out = rewritten(&bundle);
        assert!(!out.contains_key("external-controller-unix"));
        assert_eq!(yaml::str_of(&out, "external-ui"), Some("ui"));

        let providers = out["proxy-providers"].as_mapping().unwrap();
        let local = providers["local"]["path"].as_str().unwrap();
        assert!(local.starts_with("providers/") && local.ends_with(".yaml"), "{local}");
        assert_eq!(file(&bundle, local).content, b"proxies: []");
        assert!(!file(&bundle, local).seed);
        // 缓存还不存在：只改路径
        let remote = providers["remote"]["path"].as_str().unwrap();
        assert!(remote.starts_with("providers/") && remote != local);
        assert!(bundle.bundle.files.iter().all(|f| f.path != remote));
        assert!(!providers["nopath"].as_mapping().unwrap().contains_key("path"));

        let rules = out["rule-providers"].as_mapping().unwrap();
        let ads = rules["ads"]["path"].as_str().unwrap();
        assert!(ads.ends_with(".mrs"));
        assert_eq!(file(&bundle, ads).content, [1, 2, 3]);
        assert!(file(&bundle, ads).seed);
        assert!(!rules["inline"].as_mapping().unwrap().contains_key("path"));
        assert!(bundle.warnings.is_empty());
    }

    #[test]
    fn file_providers_must_stay_inside_home() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("nodes.yaml"), "proxies: []").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("mihomo");
        std::fs::create_dir(&home).unwrap();
        for path in [outside.path().join("nodes.yaml").display().to_string(), "../../nodes.yaml".into()] {
            let config = parse(&format!("proxy-providers:\n  p:\n    type: file\n    path: '{path}'\n"));
            let e = build(&config, &home).unwrap_err();
            assert_eq!(e.kind, ErrorKind::ServiceBundle);
            assert!(e.detail.starts_with("proxy-providers.p.path: "), "{}", e.detail);
        }
        let config = parse("rule-providers:\n  r:\n    type: file\n    behavior: domain\n    path: missing.yaml\n");
        assert!(build(&config, &home).unwrap_err().detail.starts_with("rule-providers.r.path: "));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_home_are_rejected() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "x").unwrap();
        let home = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), home.path().join("link.yaml")).unwrap();
        let config = parse("proxy-providers:\n  p:\n    type: file\n    path: link.yaml\n");
        assert_eq!(build(&config, home.path()).unwrap_err().kind, ErrorKind::ServiceBundle);
    }

    #[test]
    fn copies_key_files_and_warns_on_failures() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("id_ed25519"), "key").unwrap();
        std::fs::write(home.path().join("client.crt"), "cert").unwrap();
        let config = parse(
            "proxies:\n\
             - {name: s, type: ssh, server: a, port: 22, private-key: id_ed25519}\n\
             - {name: t, type: trojan, server: a, port: 443, certificate: client.crt, private-key: missing.key}\n\
             - {name: u, type: trojan, server: a, port: 443, certificate: client.crt}\n\
             - {name: w, type: wireguard, server: a, port: 51820, private-key: 'abc/def='}\n\
             - {name: p, type: ssh, server: a, port: 22, private-key: \"-----BEGIN OPENSSH PRIVATE KEY-----\\nx\"}\n",
        );
        let bundle = build(&config, home.path()).unwrap();
        let out = rewritten(&bundle);
        let proxies = out["proxies"].as_sequence().unwrap();
        let key = proxies[0]["private-key"].as_str().unwrap();
        assert!(key.starts_with("files/"));
        assert_eq!(file(&bundle, key).content, b"key");
        let cert = proxies[1]["certificate"].as_str().unwrap();
        assert!(cert.starts_with("files/") && cert.ends_with(".crt"));
        assert_eq!(proxies[2]["certificate"].as_str(), Some(cert));
        assert_eq!(bundle.bundle.files.len(), 2);
        // 失败的保持原样
        assert_eq!(proxies[1]["private-key"].as_str(), Some("missing.key"));
        assert_eq!(proxies[3]["private-key"].as_str(), Some("abc/def="));
        assert!(proxies[4]["private-key"].as_str().unwrap().starts_with("-----BEGIN"));
        assert_eq!(bundle.warnings.len(), 1);
        assert!(bundle.warnings[0].starts_with("proxies.t.private-key: "), "{:?}", bundle.warnings);
    }

    #[test]
    fn reports_the_largest_files() {
        let home = tempfile::tempdir().unwrap();
        let mut config = String::from("proxy-providers:\n");
        // 每个 provider 文件 20 MiB，四个超过 64 MiB
        let content = vec![b'#'; 20 << 20];
        for i in 0..4 {
            std::fs::write(home.path().join(format!("p{i}.yaml")), &content).unwrap();
            config.push_str(&format!("  p{i}:\n    type: file\n    path: p{i}.yaml\n"));
        }
        let e = build(&parse(&config), home.path()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::ServiceBundle);
        assert!(e.detail.contains("over the 64.0 MiB limit"), "{}", e.detail);
        assert_eq!(e.detail.matches("(20.0 MiB)").count(), 3, "{}", e.detail);
    }
}
