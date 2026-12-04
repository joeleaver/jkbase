//! The non-build artifacts of a deployment: the host-authored `_`-prefixed config sidecars
//! and committed static site content, every write charged to the job (`workspace`).

use super::manifest::resolve_in_source;
use super::workspace::{Charge, ops};
use anyhow::{Context, Result};
use jkbase_common::config::{ProjectConfig, resolve_egress};
use std::path::Path;

pub(super) fn assemble_sidecars(
    c: &mut impl Charge,
    config: &ProjectConfig,
    staged: &Path,
) -> Result<()> {
    if let Some(j) = config.routes_json() {
        ops::write_file(c, &staged.join("_routes.json"), j.as_bytes())?;
    }
    if let Some(j) = config.sites_json() {
        ops::write_file(c, &staged.join("_sites.json"), j.as_bytes())?;
    }
    if let Some(j) = config.domains_json() {
        ops::write_file(c, &staged.join("_domains.json"), j.as_bytes())?;
    }
    if let Some(j) = config.schedules_json() {
        ops::write_file(c, &staged.join("_schedules.json"), j.as_bytes())?;
    }
    // Managed DB marker (engine/schema/rules; NEVER the admin token — that rides the
    // reserved channel, injected host-side at build_metadata_image). Its presence drives
    // both compute_layer_plan (attach the rhypedb runtime) and the agent's DB supervisor.
    if let Some(j) = config.database_json() {
        ops::write_file(c, &staged.join("_database.json"), j.as_bytes())?;
    }
    // Raw L4 ports marker (name/proto/guest_port; NEVER a host-asserted external_port or
    // agent_udp_port — those the host allocates at deploy and delivers over the reserved
    // `_l4.json` channel). Its presence drives the host's port allocation + firewall open.
    if let Some(j) = config.l4_json() {
        ops::write_file(c, &staged.join("_l4_ports.json"), j.as_bytes())?;
    }

    // Stamp each function's RESOLVED public-egress policy into its `_functions/{name}.json`
    // sidecar. Precedence (project ceiling × per-function) is collapsed HERE, host-side,
    // into one concrete `ResolvedEgress` so the agent receives exactly one immutable state
    // and never parses `jkbase.toml` nor re-derives precedence (P0-EGRESS-POLICY-HOST-
    // RESOLVED). Written before the `.wasm` is staged and before deploy-time secret
    // injection, both of which merge into (never clobber) this sidecar.
    if !config.functions.is_empty() {
        let functions_dir = staged.join("_functions");
        ops::create_dir_all(c, &functions_dir)?;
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
                ops::write_file(c, &sidecar, &serde_json::to_vec_pretty(&obj)?)?;
            }
        }
    }
    Ok(())
}

/// Committed static site content, hard-linked from the unpacked upload (which the job holds
/// until teardown) into its staged slot: `_site_<name>/` for a named site, the guarded staged
/// ROOT for the single default site (see `ops::link_tree`).
pub(super) fn assemble_sites(
    c: &mut impl Charge,
    config: &ProjectConfig,
    src_dir: &Path,
    staged: &Path,
) -> Result<()> {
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
                ops::link_tree(c, &dir, &staged.join(format!("_site_{}", site.name)), false)?;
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
            ops::link_tree(c, &site_dir, staged, true)?;
        }
    }
    Ok(())
}
