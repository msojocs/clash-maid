//! 工作区 crate 之间的依赖方向（docs/01-overview.md §6）：`cargo xtask deps`。
//!
//! 每个成员只能直接依赖 [`ALLOWED`] 中为它列出的成员，dev 和 build 依赖也算；GPUI 只能出现在应用的依赖树中，
//! 内核管理、配置和特权服务都不能带上界面的代码。

use std::collections::{BTreeSet, HashMap};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// 成员 → 它可以直接依赖的成员。新增成员时要加在这里
const ALLOWED: [(&str, &[&str]); 8] = [
    ("clash-master", &["cg-core", "cg-config", "cg-mihomo", "cg-platform"]),
    ("cg-core", &["cg-config", "cg-mihomo", "cg-platform", "cg-service-ipc"]),
    ("cg-config", &[]),
    ("cg-mihomo", &[]),
    ("cg-platform", &[]),
    ("cg-service-ipc", &[]),
    // 特权服务保持小而可审计，不依赖内核管理和配置
    ("clash-master-service", &["cg-service-ipc"]),
    // 开发工具，不打包
    ("xtask", &["cg-platform", "cg-service-ipc"]),
];
/// 只有它可以依赖 GPUI
const UI_MEMBER: &str = "clash-master";
/// GPUI 和 GPUI Kit 的库名都以它开头
const UI_PREFIX: &str = "gpui";

pub fn run() -> Result<()> {
    let meta = metadata()?;
    let problems = check(&meta)?;
    if !problems.is_empty() {
        bail!("dependency direction violated:\n  {}", problems.join("\n  "));
    }
    println!("dependency direction ok ({} members)", meta.workspace_members.len());
    Ok(())
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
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

/// 不按平台过滤，各平台的依赖都在里面
fn metadata() -> Result<Metadata> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked"])
        .output()
        .context("failed to run cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).context("parsing cargo metadata")
}

fn check(meta: &Metadata) -> Result<Vec<String>> {
    let packages: HashMap<&str, &Package> = meta.packages.iter().map(|p| (p.id.as_str(), p)).collect();
    let nodes: HashMap<&str, &Node> = meta.resolve.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let name = |id: &str| packages.get(id).map(|p| p.name.as_str()).with_context(|| format!("{id} has no package"));
    let node = |id: &str| nodes.get(id).copied().with_context(|| format!("{id} is not in the resolve graph"));
    let members: BTreeSet<&str> = meta.workspace_members.iter().map(String::as_str).collect();

    let mut problems = Vec::new();
    for &id in &members {
        let member = name(id)?;
        let Some((_, allowed)) = ALLOWED.iter().find(|(m, _)| *m == member) else {
            problems.push(format!("{member} is not listed in xtask/src/deps.rs"));
            continue;
        };
        for dep in &node(id)?.deps {
            let dep_name = name(&dep.pkg)?;
            if members.contains(dep.pkg.as_str()) && !allowed.contains(&dep_name) {
                problems.push(format!("{member} must not depend on {dep_name}"));
            }
        }
        if member == UI_MEMBER {
            continue;
        }
        // 打包进程序的依赖树，不含 dev 依赖
        let mut stack = vec![id];
        let mut seen = BTreeSet::new();
        let mut ui = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            let dep_name = name(id)?;
            if dep_name.starts_with(UI_PREFIX) {
                ui.insert(dep_name);
            }
            let shipped = |dep: &&NodeDep| dep.dep_kinds.iter().any(|k| k.kind.as_deref() != Some("dev"));
            stack.extend(node(id)?.deps.iter().filter(shipped).map(|dep| dep.pkg.as_str()));
        }
        if !ui.is_empty() {
            let ui: Vec<&str> = ui.into_iter().collect();
            problems.push(format!("{member} pulls in {}; only {UI_MEMBER} may depend on GPUI", ui.join(", ")));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `edges` 是“依赖方 依赖 [dev]”，以 `cg-`、`clash-master` 开头的是成员
    fn meta(edges: &[&str]) -> Metadata {
        let mut names = BTreeSet::new();
        let mut deps: HashMap<&str, Vec<NodeDep>> = HashMap::new();
        for edge in edges {
            let parts: Vec<&str> = edge.split(' ').collect();
            names.extend([parts[0], parts[1]]);
            let kind = parts.get(2).map(|k| k.to_string());
            deps.entry(parts[0]).or_default().push(NodeDep { pkg: parts[1].into(), dep_kinds: vec![DepKind { kind }] });
        }
        let is_member = |n: &&&str| n.starts_with("cg-") || n.starts_with("clash-master");
        Metadata {
            packages: names.iter().map(|n| Package { id: n.to_string(), name: n.to_string() }).collect(),
            workspace_members: names.iter().filter(is_member).map(|n| n.to_string()).collect(),
            resolve: Resolve {
                nodes: names
                    .iter()
                    .map(|n| Node { id: n.to_string(), deps: deps.remove(n).unwrap_or_default() })
                    .collect(),
            },
        }
    }

    #[test]
    fn checks_the_direction() {
        let ok = meta(&[
            "clash-master cg-core",
            "clash-master gpui-kit",
            "gpui-kit gpui-pre",
            "cg-core cg-config",
            "cg-core cg-service-ipc",
            "cg-core tokio",
            "clash-master-service cg-service-ipc",
            "cg-config gpui-kit dev",
        ]);
        assert_eq!(check(&ok).unwrap(), Vec::<String>::new());

        let bad = meta(&[
            "cg-config cg-core dev",
            "clash-master-service cg-service-ipc",
            "cg-service-ipc helper",
            "helper gpui-pre",
            "cg-extra cg-config",
        ]);
        assert_eq!(
            check(&bad).unwrap(),
            [
                "cg-config must not depend on cg-core",
                "cg-extra is not listed in xtask/src/deps.rs",
                "cg-service-ipc pulls in gpui-pre; only clash-master may depend on GPUI",
                "clash-master-service pulls in gpui-pre; only clash-master may depend on GPUI",
            ]
        );
    }
}
