//! 第三方许可证清单（docs/08-roadmap.md §许可证）：`cargo xtask licenses [--check]`。
//!
//! 用 `cargo metadata` 找出各发布目标打包进程序的依赖（不含 dev 依赖），检查它们的许可证都能与 GPL-3.0 一起使用，
//! 再把每个库包里的许可证文件写进 [`OUTPUT`]，内容相同的只写一次。包里没有许可证正文的库附上
//! `xtask/licenses/` 中的 SPDX 标准文本。

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// 发布的目标（docs/08-roadmap.md 的 CI 表）
const TARGETS: [&str; 3] = ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"];
/// 相对仓库根目录，应用内嵌它，安装包附带它
const OUTPUT: &str = "assets/THIRD-PARTY-LICENSES.txt";
const STANDARD_TEXTS: &str = "xtask/licenses";
/// 不打包进程序的工作区成员
const DEV_MEMBERS: [&str; 1] = ["xtask"];

/// 能与 GPL-3.0 一起使用的许可证（SPDX 标识）
const COMPATIBLE: [&str; 19] = [
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "ISC",
    "LGPL-2.1-or-later",
    "LGPL-3.0-only",
    "LGPL-3.0-or-later",
    "MIT",
    "MIT-0",
    "MPL-2.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Unlicense",
    "Zlib",
];
const COMPATIBLE_EXCEPTIONS: [&str; 1] = ["LLVM-exception"];

/// 文件名以这些开头（不分大小写）的是许可证文件，前三种是许可证正文
const LICENSE_FILES: [&str; 5] = ["licen", "copying", "unlicense", "notice", "copyright"];
const LICENSE_TEXTS: usize = 3;
const RULE: &str = "--------------------------------------------------------------------------------";
const WIDTH: usize = 100;

pub fn run(check: bool) -> Result<()> {
    let root = workspace_root()?;
    let crates = crates(&root)?;
    let incompatible: Vec<String> = crates
        .values()
        .filter(|c| !compatible(&c.license))
        .map(|c| format!("{} {}: {}", c.name, c.version, c.license))
        .collect();
    if !incompatible.is_empty() {
        bail!("licenses not known to be compatible with GPL-3.0:\n  {}", incompatible.join("\n  "));
    }
    let text = render(&root, &crates)?;
    let output = root.join(OUTPUT);
    if check {
        let current = std::fs::read_to_string(&output).unwrap_or_default();
        if current != text {
            bail!("{OUTPUT} is out of date; run `cargo xtask licenses`");
        }
        println!("{OUTPUT} is up to date ({} crates)", crates.len());
    } else {
        std::fs::write(&output, text).with_context(|| format!("writing {OUTPUT}"))?;
        println!("wrote {OUTPUT} ({} crates)", crates.len());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
    workspace_root: PathBuf,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    license_file: Option<PathBuf>,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<NodeDep>,
}

#[derive(Deserialize)]
struct NodeDep {
    pkg: String,
    dep_kinds: Vec<DepKind>,
}

#[derive(Deserialize)]
struct DepKind {
    /// 普通依赖为 null
    kind: Option<String>,
}

struct Crate {
    name: String,
    version: String,
    /// SPDX 表达式；包里只给了许可证文件时为 `LicenseRef-file`
    license: String,
    /// 包里的许可证文件：文件名、内容
    files: Vec<(String, String)>,
}

impl Crate {
    fn label(&self) -> String {
        format!("{} {}", self.name, self.version)
    }

    /// 只有 NOTICE、COPYRIGHT 这类说明，没有许可证正文
    fn lacks_text(&self) -> bool {
        let is_text = |name: &str| LICENSE_FILES[..LICENSE_TEXTS].iter().any(|p| name.to_lowercase().starts_with(p));
        !self.files.iter().any(|(name, _)| is_text(name.rsplit('/').next().unwrap_or(name)))
    }
}

fn metadata(target: &str) -> Result<Metadata> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked", "--filter-platform", target])
        .output()
        .context("failed to run cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).context("parsing cargo metadata")
}

fn workspace_root() -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output()
        .context("failed to run cargo locate-project")?;
    let manifest = PathBuf::from(String::from_utf8(output.stdout)?.trim());
    manifest.parent().map(Path::to_owned).context("no workspace root")
}

/// 各目标打包进程序的库的并集，按名字和版本排序
fn crates(root: &Path) -> Result<BTreeMap<(String, String), Crate>> {
    let mut crates = BTreeMap::new();
    for target in TARGETS {
        let meta = metadata(target)?;
        if meta.workspace_root != root {
            bail!("cargo metadata returned another workspace: {}", meta.workspace_root.display());
        }
        let packages: HashMap<&str, &Package> = meta.packages.iter().map(|p| (p.id.as_str(), p)).collect();
        let nodes: HashMap<&str, &Node> = meta.resolve.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let members: BTreeSet<&str> = meta.workspace_members.iter().map(String::as_str).collect();
        let mut stack: Vec<&str> =
            members.iter().copied().filter(|id| !DEV_MEMBERS.contains(&packages[id].name.as_str())).collect();
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let node = nodes.get(id).with_context(|| format!("{id} is not in the resolve graph"))?;
            let shipped = |dep: &&NodeDep| dep.dep_kinds.iter().any(|k| k.kind.as_deref() != Some("dev"));
            stack.extend(node.deps.iter().filter(shipped).map(|dep| dep.pkg.as_str()));
        }
        for id in seen.into_iter().filter(|id| !members.contains(id)) {
            let package = packages[id];
            let key = (package.name.clone(), package.version.clone());
            if let Entry::Vacant(entry) = crates.entry(key) {
                entry.insert(read_crate(package)?);
            }
        }
    }
    Ok(crates)
}

fn read_crate(package: &Package) -> Result<Crate> {
    let dir = package.manifest_path.parent().context("manifest without a directory")?;
    let mut paths = BTreeSet::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if LICENSE_FILES.iter().any(|prefix| name.starts_with(prefix)) && entry.file_type()?.is_file() {
            paths.insert(entry.path());
        }
    }
    if let Some(file) = &package.license_file {
        paths.insert(dir.join(file));
    }
    let mut files = Vec::new();
    for path in paths {
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let name = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        files.push((name, normalize(&String::from_utf8_lossy(&bytes))));
    }
    let license = match (&package.license, &package.license_file) {
        (Some(license), _) => license.trim().to_owned(),
        (None, Some(_)) => "LicenseRef-file".to_owned(),
        (None, None) => bail!("{} {} declares no license", package.name, package.version),
    };
    Ok(Crate { name: package.name.clone(), version: package.version.clone(), license, files })
}

/// 统一换行、去掉行尾空白和首尾的空行，内容相同的文件只写一次
fn normalize(text: &str) -> String {
    let lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().map(str::trim_end).collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

fn render(root: &Path, crates: &BTreeMap<(String, String), Crate>) -> Result<String> {
    let mut out = String::new();
    out.push_str("Third-party licenses\n====================\n\n");
    let intro = format!(
        "Clash GPUI is licensed under GPL-3.0-only. Its builds for {} include the {} Rust crates listed below. \
         Their licenses are reproduced after the list; files with the same text are shown once.",
        TARGETS.join(", "),
        crates.len()
    );
    out.push_str(&wrap(intro.split(' ')));
    out.push_str("\nGenerated by `cargo xtask licenses`. Do not edit.\n\n");

    out.push_str("Crates\n------\n\n");
    let width = crates.values().map(|c| c.label().len()).max().unwrap_or(0);
    for c in crates.values() {
        out.push_str(&format!("{:width$}  {}\n", c.label(), c.license));
    }

    // 内容 → 用到它的库和文件名，按第一次出现的顺序
    let mut texts: Vec<(&str, Vec<String>)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut standard: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in crates.values() {
        for (file, text) in &c.files {
            let slot = *index.entry(text).or_insert_with(|| {
                texts.push((text, Vec::new()));
                texts.len() - 1
            });
            texts[slot].1.push(format!("{} ({file})", c.label()));
        }
        if c.lacks_text() {
            for id in license_ids(&c.license) {
                standard.entry(id).or_default().push(c.label());
            }
        }
    }

    out.push_str("\nLicense texts\n-------------\n");
    for (text, users) in &texts {
        out.push_str(&format!("\n{RULE}\n"));
        out.push_str(&wrap_list("Used by:", users));
        out.push_str(&format!("\n{text}\n"));
    }
    for (id, users) in &standard {
        let path = root.join(STANDARD_TEXTS).join(format!("{id}.txt"));
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!("{} has no license file; add the SPDX text of {id} to {}", users[0], path.display())
        })?;
        out.push_str(&format!("\n{RULE}\n"));
        let head = format!("Standard text of {id}, for crates whose packages include no license text:");
        out.push_str(&wrap_list(&head, users));
        out.push_str(&format!("\n{}\n", normalize(&text)));
    }
    Ok(out)
}

/// 折行，词之间用空格分开，一个词不拆开，每行以换行结尾
fn wrap(words: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut out = String::new();
    let mut line = String::new();
    for word in words {
        let word = word.as_ref();
        if !line.is_empty() && line.len() + 1 + word.len() > WIDTH {
            out.push_str(&line);
            out.push('\n');
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    out.push_str(&line);
    out.push('\n');
    out
}

/// `head` 后接逗号分隔的列表，按项折行
fn wrap_list(head: &str, items: &[String]) -> String {
    let last = items.len().saturating_sub(1);
    let items = items.iter().enumerate().map(|(i, item)| if i < last { format!("{item},") } else { item.clone() });
    wrap(head.split(' ').map(str::to_owned).chain(items))
}

/// SPDX 表达式中出现的许可证，不含例外
fn license_ids(expr: &str) -> BTreeSet<String> {
    let tokens = tokenize(expr);
    let mut ids = BTreeSet::new();
    let mut after_with = false;
    for token in tokens {
        match token.as_str() {
            "(" | ")" | "AND" | "OR" => {}
            "WITH" => {
                after_with = true;
                continue;
            }
            id if !after_with => {
                ids.insert(id.to_owned());
            }
            _ => {}
        }
        after_with = false;
    }
    ids
}

/// 旧写法 `MIT/Apache-2.0` 中的 `/` 当作 OR
fn tokenize(expr: &str) -> Vec<String> {
    expr.replace('/', " OR ").replace('(', " ( ").replace(')', " ) ").split_whitespace().map(str::to_owned).collect()
}

/// 表达式中能选出一组都兼容的许可证。认不出的写法算不兼容
fn compatible(expr: &str) -> bool {
    let tokens = tokenize(expr);
    let mut parser = Parser { tokens: &tokens, pos: 0 };
    matches!(parser.or(), Some(true)) && parser.pos == tokens.len()
}

/// or := and ("OR" and)*；and := atom ("AND" atom)*；atom := "(" or ")" | id ["WITH" id]
struct Parser<'a> {
    tokens: &'a [String],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(String::as_str)
    }

    fn next(&mut self) -> Option<&str> {
        let token = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(token)
    }

    fn or(&mut self) -> Option<bool> {
        let mut ok = self.and()?;
        while self.peek() == Some("OR") {
            self.pos += 1;
            ok |= self.and()?;
        }
        Some(ok)
    }

    fn and(&mut self) -> Option<bool> {
        let mut ok = self.atom()?;
        while self.peek() == Some("AND") {
            self.pos += 1;
            ok &= self.atom()?;
        }
        Some(ok)
    }

    fn atom(&mut self) -> Option<bool> {
        if self.peek() == Some("(") {
            self.pos += 1;
            let ok = self.or()?;
            return (self.next()? == ")").then_some(ok);
        }
        let id = self.next()?.to_owned();
        if ["(", ")", "AND", "OR", "WITH"].contains(&id.as_str()) {
            return None;
        }
        let mut ok = COMPATIBLE.contains(&id.as_str());
        if self.peek() == Some("WITH") {
            self.pos += 1;
            ok &= COMPATIBLE_EXCEPTIONS.contains(&self.next()?);
        }
        Some(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_expressions() {
        for ok in [
            "MIT",
            "MIT OR Apache-2.0",
            "MIT/Apache-2.0",
            "Apache-2.0 / MIT",
            "(MIT OR Apache-2.0) AND Unicode-3.0",
            "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT",
            "Apache-2.0 OR GPL-2.0-only",
        ] {
            assert!(compatible(ok), "{ok}");
        }
        for bad in ["GPL-2.0-only", "MIT AND GPL-2.0-only", "SSPL-1.0", "MIT OR", "(MIT", "MIT)", "", "LicenseRef-file"]
        {
            assert!(!compatible(bad), "{bad}");
        }
        let ids: Vec<_> = license_ids("(Apache-2.0 WITH LLVM-exception OR MIT) AND Zlib").into_iter().collect();
        assert_eq!(ids, ["Apache-2.0", "MIT", "Zlib"]);
    }

    #[test]
    fn normalizes_and_wraps() {
        assert_eq!(normalize("\u{feff}\r\nMIT License  \r\n\r\nText\t\r\n\r\n"), "MIT License\n\nText");
        let wrapped = wrap(["word"; 60]);
        assert!(wrapped.lines().all(|line| line.len() <= WIDTH));
        assert_eq!(wrapped.split_whitespace().count(), 60);
        let items: Vec<String> = (0..30).map(|i| format!("crate-{i} 1.0.0 (LICENSE)")).collect();
        let wrapped = wrap_list("Used by:", &items);
        assert!(wrapped.lines().all(|line| line.len() <= WIDTH && !line.ends_with("1.0.0")));
        assert!(wrapped.starts_with("Used by: crate-0 1.0.0 (LICENSE), crate-1"));
        assert!(wrapped.ends_with("crate-29 1.0.0 (LICENSE)\n"));
    }
}
