//! The non-build artifacts of a deployment: the host-authored `_`-prefixed config sidecars
//! and committed static site content, plus the guarded copies and the source untar.

use super::host_writes::{BLOCK, WriteLimit, file_cost};
use super::manifest::resolve_in_source;
use anyhow::{Context, Result};
use jkbase_common::config::{ProjectConfig, resolve_egress};
use std::path::Path;
use tracing::warn;

const EXCLUDED_FILES: &[&str] = &["jkbase.toml", "Dockerfile"];
const EXCLUDED_DIRS: &[&str] = &["node_modules", ".git", "target"];

pub(super) fn assemble_sidecars(config: &ProjectConfig, staged: &Path) -> Result<()> {
    if let Some(j) = config.routes_json() {
        std::fs::write(staged.join("_routes.json"), j)?;
    }
    if let Some(j) = config.sites_json() {
        std::fs::write(staged.join("_sites.json"), j)?;
    }
    if let Some(j) = config.domains_json() {
        std::fs::write(staged.join("_domains.json"), j)?;
    }
    if let Some(j) = config.schedules_json() {
        std::fs::write(staged.join("_schedules.json"), j)?;
    }
    // Managed DB marker (engine/schema/rules; NEVER the admin token — that rides the
    // reserved channel, injected host-side at build_metadata_image). Its presence drives
    // both compute_layer_plan (attach the rhypedb runtime) and the agent's DB supervisor.
    if let Some(j) = config.database_json() {
        std::fs::write(staged.join("_database.json"), j)?;
    }
    // Raw L4 ports marker (name/proto/guest_port; NEVER a host-asserted external_port or
    // agent_udp_port — those the host allocates at deploy and delivers over the reserved
    // `_l4.json` channel). Its presence drives the host's port allocation + firewall open.
    if let Some(j) = config.l4_json() {
        std::fs::write(staged.join("_l4_ports.json"), j)?;
    }

    // Stamp each function's RESOLVED public-egress policy into its `_functions/{name}.json`
    // sidecar. Precedence (project ceiling × per-function) is collapsed HERE, host-side,
    // into one concrete `ResolvedEgress` so the agent receives exactly one immutable state
    // and never parses `jkbase.toml` nor re-derives precedence (P0-EGRESS-POLICY-HOST-
    // RESOLVED). Written before the `.wasm` is staged and before deploy-time secret
    // injection, both of which merge into (never clobber) this sidecar.
    if !config.functions.is_empty() {
        let functions_dir = staged.join("_functions");
        std::fs::create_dir_all(&functions_dir)?;
        let project_ceiling = config
            .hosting
            .as_ref()
            .and_then(|h| h.function_egress.as_ref());
        for (name, f) in &config.functions {
            let resolved = resolve_egress(project_ceiling, f.egress.as_ref());
            let sidecar = functions_dir.join(format!("{name}.json"));
            // Merge into any existing sidecar (preserve a future `runtime`/`env`); create
            // it otherwise. Only the `egress` key is host-authored here.
            let mut obj: serde_json::Value = match std::fs::read(&sidecar) {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse function sidecar {}", sidecar.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
                Err(e) => return Err(e).with_context(|| format!("read {}", sidecar.display())),
            };
            if let Some(map) = obj.as_object_mut() {
                map.insert("egress".to_string(), serde_json::to_value(&resolved)?);
                std::fs::write(&sidecar, serde_json::to_vec_pretty(&obj)?)?;
            }
        }
    }
    Ok(())
}

pub(super) fn assemble_sites(config: &ProjectConfig, src_dir: &Path, staged: &Path) -> Result<()> {
    let sites = config.resolved_sites();
    if config.is_multi_site() {
        for site in &sites {
            // A BUILT site's content comes from its static build target (collected
            // post-build into the same `_site_<name>/` slot), not from committed source.
            if site.built {
                continue;
            }
            let site_dir = resolve_in_source(src_dir, &site.public, "site public dir")
                .with_context(|| format!("site '{}'", site.name))?;
            if let Some(dir) = site_dir.filter(|d| d.is_dir()) {
                copy_filtered(&dir, &staged.join(format!("_site_{}", site.name)))?;
            }
        }
    } else if let Some(site) = sites.first() {
        // Skip the committed-copy for a built default site — the static build fills the
        // staged root.
        if site.built {
            return Ok(());
        }
        let site_dir = resolve_in_source(src_dir, &site.public, "site public dir")
            .with_context(|| format!("site '{}'", site.name))?;
        if let Some(site_dir) = site_dir.filter(|d| d.is_dir()) {
            // Single-site content lands in the staged ROOT alongside the host's `_`-prefixed
            // control artifacts — guard against a tenant clobbering them (review B-1).
            copy_filtered_guarded(&site_dir, staged)?;
        }
    }
    Ok(())
}

/// Recursively copy `src` into `dst`, skipping the build/VCS dirs and manifest
/// files (mirrors the CLI's old packaging exclusions). Symlinks are skipped.
pub(super) fn copy_filtered(src: &Path, dst: &Path) -> Result<()> {
    copy_filtered_inner(src, dst, false)
}

/// As [`copy_filtered`], but REFUSES any TOP-LEVEL entry whose name begins with `_`.
/// Used for the single-site copy into the staged ROOT, where the host's own
/// `_`-prefixed control artifacts live (`_functions/`, `_routes.json`, `_platform.json`,
/// `_servers/`, …). Without this a tenant whose site is the project root (`public = "."`)
/// could smuggle a `_functions/<fn>.json` into their source tree that overwrites the
/// host-authored, precedence-resolved egress sidecar — escaping its own `egress = false`
/// or widening past a project ceiling (adversarial-review BLOCKER B-1,
/// P0-EGRESS-POLICY-HOST-RESOLVED). The agent's static server already refuses to SERVE
/// `_`-prefixed top-level entries, so refusing to COPY them loses nothing legitimate.
/// (Site SUBdirs like `_next/` remain fine — the guard is top-level only, and multi-site
/// content lands under a namespaced `_site_<name>/`, not the root.)
pub(super) fn copy_filtered_guarded(src: &Path, dst: &Path) -> Result<()> {
    copy_filtered_inner(src, dst, true)
}

fn copy_filtered_inner(src: &Path, dst: &Path, guard_top_underscore: bool) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Top-level `_`-prefixed entries collide with host control artifacts — never copy
        // them from tenant content into the staged root.
        if guard_top_underscore && name_str.starts_with('_') {
            warn!(entry = %name_str, "refusing to copy a tenant `_`-prefixed top-level entry into the deployment root");
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        } else if ft.is_dir() {
            if EXCLUDED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            // The guard is top-level only; subdirectories may legitimately hold `_`-prefixed
            // framework dirs (e.g. `_next/`).
            copy_filtered_inner(&entry.path(), &dst.join(&name), false)?;
        } else if ft.is_file() {
            if EXCLUDED_FILES.contains(&name_str.as_ref()) {
                continue;
            }
            std::fs::copy(entry.path(), dst.join(&name))?;
        }
    }
    Ok(())
}

/// Move the files of `src` into `dst` with [`copy_filtered`]'s filter (and, with `guard`,
/// [`copy_filtered_guarded`]'s top-level `_` guard): each file is renamed, so the tree is
/// never on disk twice. `src` must be on `dst`'s filesystem (a build's workspace and its
/// staged deployment both live under the data dir); what is filtered out stays in `src` for
/// the caller to delete.
pub(super) fn move_filtered(src: &Path, dst: &Path, guard: bool) -> Result<()> {
    std::fs::create_dir_all(dst)?;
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
                move_filtered(&entry.path(), &dst.join(&name), false)?;
            }
        } else if ft.is_file() && !EXCLUDED_FILES.contains(&name_str.as_ref()) {
            let to = dst.join(&name);
            std::fs::rename(entry.path(), &to).with_context(|| {
                format!("move {} into {}", entry.path().display(), to.display())
            })?;
        }
        // Symlinks and anything else are skipped, as in `copy_filtered`.
    }
    Ok(())
}

/// Unpack a TENANT-BUILT `.tar.gz` (a build's output, never the upload) into `dest`, charging
/// each entry's host cost to `limit` BEFORE it is written: a file its data in whole blocks, any
/// other entry one block. A gzip expands without bound, so the archive's own size bounds
/// nothing; this does. Directories are created last, deepest first, as `tar::Archive::unpack`
/// does, so a read-only directory can't block its own contents.
pub(super) fn unpack_tar_gz_limited(
    reader: impl std::io::Read,
    dest: &Path,
    limit: &mut WriteLimit,
) -> Result<()> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
    let mut dirs = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let ty = entry.header().entry_type();
        let cost = if ty.is_file() || ty.is_contiguous() || ty.is_gnu_sparse() {
            file_cost(entry.size())
        } else {
            BLOCK
        };
        limit.charge(cost, "the built site's unpacked files")?;
        if ty.is_dir() {
            dirs.push(entry);
        } else {
            entry.unpack_in(dest)?;
        }
    }
    dirs.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut dir in dirs {
        dir.unpack_in(dest)?;
    }
    Ok(())
}

pub(super) fn unpack_tar_gz(bytes: &[u8], dest: &Path) -> Result<()> {
    // tar-rs `unpack` refuses entries that escape `dest` (no `..`/absolute
    // traversal). The hostile-code boundary is the build VM, not this untar.
    let gz = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(gz);
    archive.unpack(dest)?;
    Ok(())
}
