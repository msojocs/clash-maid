//! 安装包内置的 mihomo（docs/07-platform.md §10.4）：`cargo xtask fetch-core`。geo 数据不随安装包分发，由应用下载。
//!
//! 稳定版内核按 [`PINS`] 记录的版本和 sha256 下载，`--update` 把记录改为上游最新的稳定版。Alpha 版在上游原地覆盖，
//! 无法固定，只检查压缩包自带的 CRC。
//! 不使用 GitHub API（未登录时每小时只能请求 60 次）。下载的文件缓存在 `target/downloads/`。
//!
//! 打 AppImage 用的 type2 runtime 也在这里下载，同样按记录的 sha256 校验。

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use flate2::read::{DeflateDecoder, GzDecoder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const RELEASES: &str = "https://github.com/MetaCubeX/mihomo/releases";
const SOURCE: &str = "https://raw.githubusercontent.com/MetaCubeX/mihomo";
const ALPHA_TAG: &str = "Prerelease-Alpha";
/// 相对仓库根目录
const PINS: &str = "packaging/mihomo.json";
/// AppImage 的 runtime：版本、各架构的 sha256 和许可证的 sha256
const RUNTIME_PINS: &str = "packaging/linux/appimage-runtime.json";
const RUNTIME_RELEASES: &str = "https://github.com/AppImage/type2-runtime/releases";
const RUNTIME_SOURCE: &str = "https://raw.githubusercontent.com/AppImage/type2-runtime";
/// mihomo 的构建名；x86-64 内置 v2（docs/02-core.md §1.2）
const BUILDS: [(&str, &str, &str); 6] = [
    ("linux", "x86_64", "linux-amd64-v2"),
    ("linux", "aarch64", "linux-arm64"),
    ("macos", "x86_64", "darwin-amd64-v2"),
    ("macos", "aarch64", "darwin-arm64"),
    ("windows", "x86_64", "windows-amd64-v2"),
    ("windows", "aarch64", "windows-arm64"),
];

#[derive(Serialize, Deserialize)]
struct Pins {
    version: String,
    /// 构建名 → 发行包的 sha256
    packages: BTreeMap<String, String>,
    /// 这个版本源码中的 LICENSE，随内核一起打包
    license: String,
}

#[derive(Deserialize)]
struct RuntimePins {
    version: String,
    /// 架构 → runtime 的 sha256
    runtimes: BTreeMap<String, String>,
    license: String,
}

/// 静态链接的 type2 runtime，不依赖宿主的 libfuse2（docs/07-platform.md §10.3）
pub struct AppImageRuntime {
    pub runtime: Vec<u8>,
    /// 其中也列出了静态链接进去的库
    pub license: Vec<u8>,
}

pub struct CoreOptions {
    /// Rust 的目标三元组，默认为本机
    pub target: Option<String>,
    /// 默认为本机的 `target/cores`（开发构建在这里查找内核），其他目标的 `target/cores/<target>`
    pub out: Option<PathBuf>,
    pub alpha: bool,
}

pub fn fetch_core(options: CoreOptions) -> Result<()> {
    let root = crate::workspace_root()?;
    let (os, arch) = match &options.target {
        Some(target) => parse_target(target)?,
        None => (std::env::consts::OS, std::env::consts::ARCH),
    };
    let build = BUILDS
        .iter()
        .find(|(o, a, _)| (*o, *a) == (os, arch))
        .map(|(_, _, build)| *build)
        .with_context(|| format!("mihomo is not bundled for {os} {arch}"))?;
    let (ext, exe) = if os == "windows" { ("zip", ".exe") } else { ("gz", "") };
    let out = options.out.unwrap_or_else(|| core_dir(&root, options.target.as_deref()));
    fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;

    let pins: Pins = serde_json::from_slice(&fs::read(root.join(PINS)).with_context(|| format!("reading {PINS}"))?)
        .with_context(|| format!("parsing {PINS}"))?;
    let sha256 = pins.packages.get(build).with_context(|| format!("{PINS} has no {build} package"))?;
    let name = format!("mihomo-{build}-{}.{ext}", pins.version);
    let package = download(&root, &format!("{RELEASES}/download/{}/{name}", pins.version), &name, Some(sha256))?;
    write_core(&out.join(format!("maid-mihomo{exe}")), &extract(&package, ext)?)?;
    let license = format!("{SOURCE}/{}/LICENSE", pins.version);
    let license = download(&root, &license, &format!("mihomo-{}-LICENSE", pins.version), Some(&pins.license))?;
    fs::write(out.join("LICENSE"), license).context("writing the mihomo license")?;
    println!("mihomo {} ({build}) -> {}", pins.version, out.display());

    if options.alpha {
        let version = token(&curl(&format!("{RELEASES}/download/{ALPHA_TAG}/version.txt"))?)?;
        let name = format!("mihomo-{build}-{version}.{ext}");
        let package = download(&root, &format!("{RELEASES}/download/{ALPHA_TAG}/{name}"), &name, None)?;
        write_core(&out.join(format!("maid-mihomo-alpha{exe}")), &extract(&package, ext)?)?;
        println!("mihomo {version} ({build}) -> {}", out.display());
    }
    Ok(())
}

/// 把 [`PINS`] 改为上游最新的稳定版：下载各个构建，记下它们的 sha256
pub fn update_pins() -> Result<()> {
    let root = crate::workspace_root()?;
    let version = token(&curl(&format!("{RELEASES}/latest/download/version.txt"))?)?;
    let mut packages = BTreeMap::new();
    for (os, _, build) in BUILDS {
        let ext = if os == "windows" { "zip" } else { "gz" };
        let name = format!("mihomo-{build}-{version}.{ext}");
        let package = download(&root, &format!("{RELEASES}/download/{version}/{name}"), &name, None)?;
        // 确认能解出内核
        extract(&package, ext).with_context(|| format!("checking {name}"))?;
        packages.insert(build.to_owned(), sha256_hex(&package));
    }
    let license = format!("{SOURCE}/{version}/LICENSE");
    let license = sha256_hex(&download(&root, &license, &format!("mihomo-{version}-LICENSE"), None)?);
    let pins = Pins { version: version.clone(), packages, license };
    let mut text = serde_json::to_string_pretty(&pins)?;
    text.push('\n');
    fs::write(root.join(PINS), text).with_context(|| format!("writing {PINS}"))?;
    println!("pinned mihomo {version} in {PINS}");
    Ok(())
}

pub fn appimage_runtime(root: &Path, arch: &str) -> Result<AppImageRuntime> {
    let pins: RuntimePins =
        serde_json::from_slice(&fs::read(root.join(RUNTIME_PINS)).with_context(|| format!("reading {RUNTIME_PINS}"))?)
            .with_context(|| format!("parsing {RUNTIME_PINS}"))?;
    let version = &pins.version;
    let sha256 = pins.runtimes.get(arch).with_context(|| format!("{RUNTIME_PINS} has no runtime for {arch}"))?;
    let url = format!("{RUNTIME_RELEASES}/download/{version}/runtime-{arch}");
    let runtime = download(root, &url, &format!("appimage-runtime-{version}-{arch}"), Some(sha256))?;
    let url = format!("{RUNTIME_SOURCE}/{version}/LICENSE");
    let license = download(root, &url, &format!("appimage-runtime-{version}-LICENSE"), Some(&pins.license))?;
    Ok(AppImageRuntime { runtime, license })
}

/// `fetch-core` 默认的输出目录
pub fn core_dir(root: &Path, target: Option<&str>) -> PathBuf {
    match target {
        Some(target) => root.join("target/cores").join(target),
        None => root.join("target/cores"),
    }
}

/// 例如 `x86_64-unknown-linux-gnu`、`x86_64-pc-windows-msvc`、`aarch64-apple-darwin`
pub fn parse_target(target: &str) -> Result<(&'static str, &'static str)> {
    let arch = match target.split('-').next() {
        Some("x86_64") => "x86_64",
        Some("aarch64") => "aarch64",
        _ => bail!("unsupported target {target}"),
    };
    let os = match target {
        t if t.contains("-linux-") => "linux",
        t if t.contains("-windows-") => "windows",
        t if t.contains("-apple-darwin") => "macos",
        _ => bail!("unsupported target {target}"),
    };
    Ok((os, arch))
}

/// 版本号会拼进 URL，只接受简单的字符
fn token(text: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(text).unwrap_or_default().trim();
    let simple = text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    ensure!((1..=64).contains(&text.len()) && simple, "unexpected version {text:?}");
    Ok(text.to_owned())
}

/// 下载到缓存并校验 sha256。缓存中已有且 hash 一致（或者不要求 hash）时不再下载
fn download(root: &Path, url: &str, name: &str, sha256: Option<&str>) -> Result<Vec<u8>> {
    let cache = root.join("target/downloads");
    fs::create_dir_all(&cache).context("creating target/downloads")?;
    let path = cache.join(name);
    let matches = |data: &[u8]| sha256.is_none_or(|sha256| sha256_hex(data).eq_ignore_ascii_case(sha256));
    if let Ok(data) = fs::read(&path)
        && matches(&data)
    {
        return Ok(data);
    }
    println!("downloading {url}");
    let data = curl(url)?;
    if let Some(sha256) = sha256 {
        let actual = sha256_hex(&data);
        ensure!(actual.eq_ignore_ascii_case(sha256), "the sha256 of {url} is {actual}, expected {sha256}");
    }
    fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;
    Ok(data)
}

/// 用系统的 curl 下载（Windows 10 起自带），它会读取 `https_proxy` 等环境变量
fn curl(url: &str) -> Result<Vec<u8>> {
    // curl 的 `--retry` 不重试连接和 TLS 错误，`--retry-all-errors` 旧版本没有
    let mut attempt = 1;
    loop {
        let output = Command::new("curl")
            .args(["--fail", "--silent", "--show-error", "--location"])
            .args(["--proto", "=https", "--proto-redir", "=https", url])
            .output()
            .context("failed to run curl")?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let error = String::from_utf8_lossy(&output.stderr);
        if attempt == 3 {
            bail!("downloading {url} failed: {}", error.trim());
        }
        eprintln!("retrying {url}: {}", error.trim());
        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
        attempt += 1;
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub(crate) fn extract(package: &[u8], ext: &str) -> Result<Vec<u8>> {
    let mut binary = Vec::new();
    match ext {
        "gz" => {
            GzDecoder::new(package).read_to_end(&mut binary).context("the package is damaged")?;
        }
        _ => binary = unzip_exe(package)?,
    }
    ensure!(!binary.is_empty(), "the core in the package is empty");
    Ok(binary)
}

/// 取出第一个 `.exe`。发行包里只有这一个文件，不支持 zip64
fn unzip_exe(data: &[u8]) -> Result<Vec<u8>> {
    let truncated = || anyhow::anyhow!("the zip file is truncated");
    let le = |at: usize, len: usize| -> Result<usize> {
        let bytes = at.checked_add(len).and_then(|end| data.get(at..end)).ok_or_else(truncated)?;
        Ok(bytes.iter().rev().fold(0, |n, &b| n << 8 | usize::from(b)))
    };
    let eocd = (0..=data.len().saturating_sub(22))
        .rev()
        .find(|&at| data[at..].starts_with(b"PK\x05\x06"))
        .context("not a zip file")?;
    let mut at = le(eocd + 16, 4)?;
    for _ in 0..le(eocd + 10, 2)? {
        ensure!(le(at, 4)? == 0x0201_4b50, "bad zip central directory");
        let (method, crc, packed, size) = (le(at + 10, 2)?, le(at + 16, 4)?, le(at + 20, 4)?, le(at + 24, 4)?);
        let name_len = le(at + 28, 2)?;
        let name = data.get(at + 46..at + 46 + name_len).ok_or_else(truncated)?;
        let offset = le(at + 42, 4)?;
        at += 46 + name_len + le(at + 30, 2)? + le(at + 32, 2)?;
        if !name.to_ascii_lowercase().ends_with(b".exe") {
            continue;
        }
        ensure!(le(offset, 4)? == 0x0403_4b50, "bad zip local header");
        let start = offset + 30 + le(offset + 26, 2)? + le(offset + 28, 2)?;
        let raw = data.get(start..start + packed).ok_or_else(truncated)?;
        let binary = match method {
            0 => raw.to_vec(),
            8 => {
                let mut binary = Vec::new();
                DeflateDecoder::new(raw).read_to_end(&mut binary).context("the zip file is damaged")?;
                binary
            }
            other => bail!("unsupported zip compression method {other}"),
        };
        let mut sum = flate2::Crc::new();
        sum.update(&binary);
        ensure!(binary.len() == size && sum.sum() as usize == crc, "the zip entry checksum does not match");
        return Ok(binary);
    }
    bail!("the zip file has no .exe")
}

/// 先写临时文件再改名，开发构建可能正在运行旧的内核
fn write_core(path: &Path, binary: &[u8]) -> Result<()> {
    let part = path.with_extension("part");
    fs::write(&part, binary).with_context(|| format!("writing {}", part.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&part, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&part, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_map_to_builds() {
        assert_eq!(parse_target("x86_64-unknown-linux-gnu").unwrap(), ("linux", "x86_64"));
        assert_eq!(parse_target("aarch64-pc-windows-msvc").unwrap(), ("windows", "aarch64"));
        assert_eq!(parse_target("x86_64-apple-darwin").unwrap(), ("macos", "x86_64"));
        assert_eq!(parse_target("aarch64-apple-darwin").unwrap(), ("macos", "aarch64"));
        assert!(parse_target("x86_64-unknown-freebsd").is_err());
        assert!(parse_target("riscv64gc-unknown-linux-gnu").is_err());
    }

    #[test]
    fn versions_must_be_simple() {
        assert_eq!(token(b"alpha-faf5a5e\n").unwrap(), "alpha-faf5a5e");
        assert!(token(b"v1/../x").is_err());
        assert!(token(b"").is_err());
    }

    /// 不压缩的 zip
    fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut data, mut central) = (Vec::new(), Vec::new());
        for &(name, content) in entries {
            let mut sum = flate2::Crc::new();
            sum.update(content);
            let (offset, len, size) = (data.len() as u32, name.len() as u16, content.len() as u32);
            let fields = [sum.sum().to_le_bytes(), size.to_le_bytes(), size.to_le_bytes()].concat();
            // 签名、版本、标志、方法、时间、日期；crc、大小；文件名和附加字段的长度
            data.extend([b"PK\x03\x04".as_slice(), &[20, 0, 0, 0, 0, 0, 0, 0, 0, 0], &fields].concat());
            data.extend([len.to_le_bytes(), [0, 0]].concat());
            data.extend([name.as_bytes(), content].concat());
            // 多出制作者版本、注释长度、磁盘号、内外属性和本地头的位置
            central.extend([b"PK\x01\x02".as_slice(), &[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0], &fields].concat());
            central.extend([len.to_le_bytes(), [0; 2], [0; 2], [0; 2], [0; 2]].concat());
            central.extend([[0; 4], offset.to_le_bytes()].concat());
            central.extend(name.as_bytes());
        }
        let (count, start, size) = (entries.len() as u16, data.len() as u32, central.len() as u32);
        data.extend(central);
        data.extend([b"PK\x05\x06".as_slice(), &[0; 4], &count.to_le_bytes(), &count.to_le_bytes()].concat());
        data.extend([size.to_le_bytes(), start.to_le_bytes()].concat());
        data.extend([0, 0]);
        data
    }

    #[test]
    fn unzips_the_executable() {
        let package = zip(&[("README.md", b"readme".as_slice()), ("mihomo-windows-amd64-v2.EXE", b"core")]);
        assert_eq!(extract(&package, "zip").unwrap(), b"core");
        let e = extract(&zip(&[("README.md", b"readme")]), "zip").unwrap_err();
        assert!(e.to_string().contains("no .exe"), "{e}");
        assert!(extract(&package[..package.len() - 30], "zip").is_err());
    }
}
