//! Putting the compile cache under a cargo build (`rust`, `trunk`): key it on the toolchain
//! ([`crate::compile_cache::stamp`]) and bind it over the target directory cargo resolves for
//! the app, so the build sees exactly the paths it would without a cache. Any failure leaves
//! `target/` on scratch, as without a cache, and the build goes on.

use crate::buildpack::BuildContext;
use crate::compile_cache::{report, stamp};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Bind `ctx`'s compile cache, if it has one, for a build of `targets` (empty: the host's).
/// `command(program)` builds a `cargo`/`rustc` command with the build's own environment.
/// Returns the bound target directory.
pub(super) fn bind(
    ctx: &mut BuildContext,
    targets: &[&str],
    cargo_home: &Path,
    command: impl Fn(&str) -> Command,
) -> Option<PathBuf> {
    ctx.compile_cache.as_ref()?;
    match try_bind(ctx, targets, cargo_home, &command) {
        Ok(dir) => {
            eprintln!("jkbuild: compile cache bound at {}", dir.display());
            if let Some(cc) = &ctx.compile_cache {
                report::log(&cc.describe());
            }
            Some(dir)
        }
        Err(e) => {
            report::log(&format!("jkbuild: compile cache: not used ({e:#}); building cold\n"));
            None
        }
    }
}

fn try_bind(
    ctx: &mut BuildContext,
    targets: &[&str],
    cargo_home: &Path,
    command: &impl Fn(&str) -> Command,
) -> Result<PathBuf> {
    let mut rustc = command("rustc");
    rustc.arg("-vV");
    let rustc_vv = output(rustc, "rustc -vV")?;
    let mut meta = command("cargo");
    meta.args(["metadata", "--offline", "--no-deps", "--format-version", "1"])
        .current_dir(ctx.app_dir);
    let target_dir = target_directory(output(meta, "cargo metadata")?.as_bytes())?;
    let stamp = stamp::compose(&rustc_vv, targets, ctx.workspace_root, ctx.app_dir, cargo_home)
        .context("compose the compile cache stamp")?;
    let cc = ctx.compile_cache.as_mut().context("no compile cache")?;
    cc.bind(&stamp, &target_dir).context("bind the compile cache")?;
    Ok(target_dir)
}

fn output(mut cmd: Command, what: &str) -> Result<String> {
    let out = cmd.output().with_context(|| format!("spawning `{what}`"))?;
    if !out.status.success() {
        bail!("`{what}` failed: {}", out.status);
    }
    String::from_utf8(out.stdout).with_context(|| format!("`{what}` printed non-UTF-8"))
}

/// `target_directory` from `cargo metadata`'s JSON.
fn target_directory(json: &[u8]) -> Result<PathBuf> {
    let v: serde_json::Value = serde_json::from_slice(json).context("parse cargo metadata")?;
    let dir = v
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .context("cargo metadata has no target_directory")?;
    Ok(PathBuf::from(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_target_directory() {
        let json = br#"{"packages":[],"target_directory":"/scratch/workspace/target","version":1}"#;
        assert_eq!(target_directory(json).unwrap(), PathBuf::from("/scratch/workspace/target"));
        assert!(target_directory(br#"{"version":1}"#).is_err());
        assert!(target_directory(b"not json").is_err());
    }
}
