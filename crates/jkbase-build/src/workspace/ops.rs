//! The write ops of a build job's trees (see the module docs of [`super`]): each checks that
//! its destination is in the job's trees and charges the write's host cost BEFORE making it.
//! Nothing here copies a tenant file: a byte the job already holds is hard-linked (one directory
//! entry), and a link that fails is an error, never an uncharged copy.

use super::{BLOCK, Charge, dirent_cost, file_cost};
use anyhow::{Context, Result, bail};
use jkbase_orch::build_output;
use std::path::Path;
use tracing::warn;

/// Names never taken from a tenant tree into a deployment (the CLI's old packaging
/// exclusions).
const EXCLUDED_FILES: &[&str] = &["jkbase.toml", "Dockerfile"];
const EXCLUDED_DIRS: &[&str] = &["node_modules", ".git", "target"];

/// `create_dir_all`, each directory it creates charged a block first.
pub(crate) fn create_dir_all(c: &mut impl Charge, dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    c.job().owns(dir)?;
    let missing = dir
        .ancestors()
        .take_while(|a| std::fs::symlink_metadata(a).is_err())
        .count() as u64;
    c.charge(missing * BLOCK, "the build's directories")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))
}

/// Create one directory with `mode`, charged a block.
pub(crate) fn create_dir(c: &mut impl Charge, dir: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    c.job().owns(dir)?;
    c.charge(BLOCK, "the build's directories")?;
    std::fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Write `bytes` to `path` as a new file (an old one is unlinked first, so a write never goes
/// through a hard link), charged first.
pub(crate) fn write_file(c: &mut impl Charge, path: &Path, bytes: &[u8]) -> Result<()> {
    c.job().owns(path)?;
    if let Some(parent) = path.parent() {
        create_dir_all(c, parent)?;
    }
    c.charge(file_cost(bytes.len() as u64), "a host-written build file")?;
    let _ = std::fs::remove_file(path);
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

/// Hard-link `from` — a file IN the job's trees, already charged and held until teardown — to
/// `to`: one directory entry.
pub(crate) fn link_held(c: &mut impl Charge, from: &Path, to: &Path) -> Result<()> {
    c.job().owns(from)?;
    c.job().owns(to)?;
    let name = to.file_name().context("link destination has no name")?;
    c.charge(dirent_cost(name), "a linked build file")?;
    c.job()
        .hard_link(from, to)
        .with_context(|| format!("link {} to {}", from.display(), to.display()))
}

/// Hard-link `from` — a file OUTSIDE the job's trees (a build-cache entry, which may be
/// pruned while the link lives) — to `to`: charged the file's whole cost.
pub(crate) fn link_foreign(c: &mut impl Charge, from: &Path, to: &Path) -> Result<()> {
    c.job().owns(to)?;
    let md = std::fs::symlink_metadata(from).with_context(|| format!("stat {}", from.display()))?;
    if !md.is_file() {
        bail!("{} is not a regular file", from.display());
    }
    if let Some(parent) = to.parent() {
        create_dir_all(c, parent)?;
    }
    c.charge(file_cost(md.len()), "a linked build-cache file")?;
    let _ = std::fs::remove_file(to);
    c.job()
        .hard_link(from, to)
        .with_context(|| format!("link {} to {}", from.display(), to.display()))
}

/// A symlink at `to` pointing at `target`, charged a block.
pub(crate) fn symlink(c: &mut impl Charge, target: &Path, to: &Path) -> Result<()> {
    c.job().owns(to)?;
    c.charge(BLOCK, "a build symlink")?;
    std::os::unix::fs::symlink(target, to).with_context(|| format!("symlink {}", to.display()))
}

/// What [`link_tree`] leaves out besides what no deployment ever holds.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LeaveOut {
    /// TOP-LEVEL names beginning with `_`: `dst` is the staged root.
    pub control: bool,
    /// Names beginning with `.`, at every level, but for the top-level `.well-known` (RFC 8615:
    /// there to be fetched). `.env` and the like, in a folder nobody named for publishing.
    pub dotfiles: bool,
}

/// Link the regular files of `src` (in the job's trees) into `dst`, skipping the build/VCS dirs,
/// the manifest files and symlinks. With `out.control`, a TOP-LEVEL entry whose name begins with `_`
/// is refused too: `dst` is then the staged ROOT, where the host's own `_`-prefixed control
/// artifacts live (`_functions/`, `_routes.json`, `_servers/`, …). Without it a tenant whose
/// site is the project root (`public = "."`) could smuggle a `_functions/<fn>.json` that
/// overwrites the host-resolved egress sidecar (adversarial-review BLOCKER B-1,
/// P0-EGRESS-POLICY-HOST-RESOLVED). The agent's static server already refuses to SERVE
/// `_`-prefixed top-level entries, so refusing them loses nothing legitimate; subdirectories
/// (`_next/`) are fine.
pub(crate) fn link_tree(c: &mut impl Charge, src: &Path, dst: &Path, out: LeaveOut) -> Result<()> {
    link_level(c, src, dst, out, true)
}

fn link_level(c: &mut impl Charge, src: &Path, dst: &Path, out: LeaveOut, top: bool) -> Result<()> {
    create_dir_all(c, dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if out.control && top && name_str.starts_with('_') {
            warn!(entry = %name_str, "refusing a tenant `_`-prefixed top-level entry in the deployment root");
            continue;
        }
        if out.dotfiles && name_str.starts_with('.') && !(top && name_str == ".well-known") {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if !EXCLUDED_DIRS.contains(&name_str.as_ref()) {
                link_level(c, &entry.path(), &dst.join(&name), out, false)?;
            }
        } else if ft.is_file() && !EXCLUDED_FILES.contains(&name_str.as_ref()) {
            let to = dst.join(&name);
            let _ = std::fs::remove_file(&to);
            link_held(c, &entry.path(), &to)?;
        }
        // Symlinks and anything else are skipped.
    }
    Ok(())
}

/// Move the files of `src` into `dst` with [`link_tree`]'s filter, `guard` being its
/// [`LeaveOut::control`]: each file is
/// renamed (its bytes are already held), each directory made in `dst` charged. Both are in the
/// job's trees, on one filesystem; what is filtered out stays in `src` for the caller to delete.
pub(crate) fn move_tree(c: &mut impl Charge, src: &Path, dst: &Path, guard: bool) -> Result<()> {
    create_dir_all(c, dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if guard && name_str.starts_with('_') {
            warn!(entry = %name_str, "refusing to move a tenant `_`-prefixed top-level entry into the deployment root");
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if !EXCLUDED_DIRS.contains(&name_str.as_ref()) {
                move_tree(c, &entry.path(), &dst.join(&name), false)?;
            }
        } else if ft.is_file() && !EXCLUDED_FILES.contains(&name_str.as_ref()) {
            let to = dst.join(&name);
            c.job().owns(&to)?;
            // A new name in `dst`; the data blocks move with the inode.
            c.charge(dirent_cost(&name), "a moved build file")?;
            std::fs::rename(entry.path(), &to).with_context(|| {
                format!("move {} into {}", entry.path().display(), to.display())
            })?;
        }
    }
    Ok(())
}

/// Dump `guest_path` out of the (unmounted) output image to `dest`, its inode's size charged
/// BEFORE debugfs writes a byte. `Ok(false)` (nothing charged) if the build didn't produce it.
/// Both debugfs runs are the build's I/O, in its group `io`.
pub(crate) fn dump(
    c: &mut impl Charge,
    io: &jkbase_orch::host_io::BuildIo,
    image: &Path,
    guest_path: &str,
    dest: &Path,
    what: &str,
) -> Result<bool> {
    c.job().owns(dest)?;
    let class = jkbase_orch::host_io::IoClass::Build(io);
    let Some(size) = build_output::inode_size(image, guest_path, class)? else {
        return Ok(false);
    };
    if let Some(parent) = dest.parent() {
        create_dir_all(c, parent)?;
    }
    let cost = file_cost(size);
    c.charge(cost, what)?;
    match build_output::dump_file(image, guest_path, dest, size, class) {
        Ok(true) => Ok(true),
        Ok(false) => {
            c.refund(cost);
            Ok(false)
        }
        // A partial file may be on disk: its charge stays.
        Err(e) => Err(e),
    }
}
