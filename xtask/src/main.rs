//! 开发辅助命令：`cargo xtask <command>`。

use std::process::Command;

use anyhow::{Context, Result, bail};

mod licenses;

const USAGE: &str = "usage: cargo xtask <command>

commands:
  golden [--bless]   run the enhance pipeline golden tests; --bless rewrites the expected files
  licenses [--check] write assets/THIRD-PARTY-LICENSES.txt; --check fails if it is out of date";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["golden"] => golden(false),
        ["golden", "--bless"] => golden(true),
        ["licenses"] => licenses::run(false),
        ["licenses", "--check"] => licenses::run(true),
        _ => {
            eprintln!("{USAGE}");
            bail!("unknown command: {}", args.join(" "))
        }
    }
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
