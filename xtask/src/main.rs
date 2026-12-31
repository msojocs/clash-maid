//! 开发辅助命令：`cargo xtask <command>`。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

mod bundle;
mod deps;
mod fetch;
mod licenses;
mod manifest;
mod version;
mod zip;

const USAGE: &str = "usage: cargo xtask <command>

commands:
  golden [--bless]   run the enhance pipeline golden tests; --bless rewrites the expected files
  licenses [--check] write assets/THIRD-PARTY-LICENSES.txt; --check fails if it is out of date
  deps               check that the workspace crates depend on each other only in the allowed direction
  fetch-core [--target <triple>] [--out <dir>] [--alpha]
                     download the bundled stable mihomo as pinned in packaging/mihomo.json (checked
                     against its sha256); pass --alpha to also download the latest alpha core
  fetch-core --update
                     pin the latest stable mihomo in packaging/mihomo.json
  bundle --format deb|rpm|tar|appimage|nsis|zip|dmg [--target <triple>] [--cores <dir>] [--out <dir>]
                     build the release programs and package them with the cores from fetch-core,
                     or from the given directory; writes to target/bundle. nsis and zip (portable)
                     are for Windows; dmg is for macOS; nsis runs makensis, or the one in MAKENSIS
  release-manifest [--notes <file>] [--dir <dir>] [--out <file>]
                     write latest.json for the update check from the packages in target/bundle,
                     or in the given directory; the notes are Markdown
  set-version <version>
                     set the workspace version in Cargo.toml and both Cargo.lock files, and add its
                     <release> to the metainfo; run it before tagging a release, and the release
                     workflow uses it for the previews built from main";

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
        ["deps"] => deps::run(),
        ["fetch-core", "--update"] => fetch::update_pins(),
        ["fetch-core", rest @ ..] => {
            let mut options = fetch::CoreOptions { target: None, out: None, alpha: false };
            let mut rest = rest.iter().copied();
            while let Some(arg) = rest.next() {
                let mut value = || rest.next().with_context(|| format!("{arg} needs a value"));
                match arg {
                    "--target" => options.target = Some(value()?.to_owned()),
                    "--out" => options.out = Some(PathBuf::from(value()?)),
                    "--alpha" => options.alpha = true,
                    "--no-alpha" => options.alpha = false,
                    _ => return fail(),
                }
            }
            fetch::fetch_core(options)
        }
        ["bundle", rest @ ..] => {
            let (mut format, mut target, mut cores, mut out) = (None, None, None, None);
            let mut rest = rest.iter().copied();
            while let Some(arg) = rest.next() {
                let mut value = || rest.next().with_context(|| format!("{arg} needs a value"));
                match arg {
                    "--format" => format = Some(bundle::Format::parse(value()?)?),
                    "--target" => target = Some(value()?.to_owned()),
                    "--cores" => cores = Some(PathBuf::from(value()?)),
                    "--out" => out = Some(PathBuf::from(value()?)),
                    _ => return fail(),
                }
            }
            let format = format.context("--format is required")?;
            bundle::bundle(bundle::Options { format, target, cores, out })
        }
        ["release-manifest", rest @ ..] => {
            let mut options = manifest::Options { notes: None, dir: None, out: None };
            let mut rest = rest.iter().copied();
            while let Some(arg) = rest.next() {
                let mut value = || rest.next().with_context(|| format!("{arg} needs a value"));
                match arg {
                    "--notes" => options.notes = Some(PathBuf::from(value()?)),
                    "--dir" => options.dir = Some(PathBuf::from(value()?)),
                    "--out" => options.out = Some(PathBuf::from(value()?)),
                    _ => return fail(),
                }
            }
            manifest::run(options)
        }
        ["set-version", version] => version::run(version),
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
    cmd.args(["test", "-p", "cm-config", "--test", "golden"]);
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
