//! 开发辅助命令：`cargo xtask <command>`。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

mod fetch;
mod licenses;

const USAGE: &str = "usage: cargo xtask <command>

commands:
  golden [--bless]   run the enhance pipeline golden tests; --bless rewrites the expected files
  licenses [--check] write assets/THIRD-PARTY-LICENSES.txt; --check fails if it is out of date
  fetch-core [--target <triple>] [--out <dir>] [--no-alpha]
                     download the bundled mihomo: stable as pinned in packaging/mihomo.json, and the
                     latest alpha; both are checked against their sha256
  fetch-core --update
                     pin the latest stable mihomo in packaging/mihomo.json
  fetch-geo [--out <dir>]
                     download the bundled geo data and check it against the published sha256";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fail = || {
        eprintln!("{USAGE}");
        bail!("unknown command: {}", args.join(" "))
    };
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["golden"] => golden(false),
        ["golden", "--bless"] => golden(true),
        ["licenses"] => licenses::run(false),
        ["licenses", "--check"] => licenses::run(true),
        ["fetch-core", "--update"] => fetch::update_pins(),
        ["fetch-core", rest @ ..] => {
            let mut options = fetch::CoreOptions { target: None, out: None, alpha: true };
            let mut rest = rest.iter().copied();
            while let Some(arg) = rest.next() {
                let mut value = || rest.next().with_context(|| format!("{arg} needs a value"));
                match arg {
                    "--target" => options.target = Some(value()?.to_owned()),
                    "--out" => options.out = Some(PathBuf::from(value()?)),
                    "--no-alpha" => options.alpha = false,
                    _ => return fail(),
                }
            }
            fetch::fetch_core(options)
        }
        ["fetch-geo"] => fetch::fetch_geo(None),
        ["fetch-geo", "--out", out] => fetch::fetch_geo(Some(PathBuf::from(out))),
        _ => fail(),
    }
}

pub fn workspace_root() -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output()
        .context("failed to run cargo locate-project")?;
    let manifest = PathBuf::from(String::from_utf8(output.stdout)?.trim());
    manifest.parent().map(Path::to_owned).context("no workspace root")
}

fn golden(bless: bool) -> Result<()> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["test", "-p", "cg-config", "--test", "golden"]);
    if bless {
        cmd.env("CG_GOLDEN_BLESS", "1");
    }
    let status = cmd.status().context("failed to run cargo")?;
    if !status.success() {
        bail!("golden tests failed");
    }
    if bless {
        println!("expected files updated; review the changes under crates/config/tests/golden/");
    }
    Ok(())
}
