//! The non-build artifacts of a deployment: the host-authored `_`-prefixed config sidecars
//! and committed static site content, every write charged to the job (`workspace`).

use super::manifest::resolve_in_source;
use super::workspace::ops::LeaveOut;
use super::workspace::{Charge, ops};
use anyhow::{Context, Result};
use jkbase_common::config::{ProjectConfig, resolve_egress};
use std::path::{Path, PathBuf};

/// The host-authored `_`-prefixed config sidecars of `config`, rendered in memory: paths
/// relative to the staged root, and their bytes. Rendered before the job's disk admission,
/// which reserves exactly their size (`job_need`), then written by [`write_sidecars`].
pub(super) fn render_sidecars(config: &ProjectConfig) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut put = |name: &str, json: Option<String>| {
        if let Some(j) = json {
            out.push((PathBuf::from(name), j.into_bytes()));
        }
    };
    put("_routes.json", config.routes_json());
    put("_sites.json", config.sites_json());
    put("_domains.json", config.domains_json());
    put("_schedules.json", config.schedules_json());
    // Managed DB marker (engine/schema/rules; NEVER the admin token — that rides the
    // reserved channel, injected host-side at build_metadata_image). Its presence drives
    // both compute_layer_plan (attach the rhypedb runtime) and the agent's DB supervisor.
    put("_database.json", config.database_json());
    // Room for the servers' volumes: the host sizes the app VM's data disk by it.
    put("_volumes.json", config.volumes_json());
    // Raw L4 ports marker (name/proto/guest_port; NEVER a host-asserted external_port or
    // agent_udp_port — those the host allocates at deploy and delivers over the reserved
    // `_l4.json` channel). Its presence drives the host's port allocation + firewall open.
    put("_l4_ports.json", config.l4_json());
    // Managed mail (M4): the project's `[mail.inbound]` rules, folded. The host reads the LIVE
    // tree's copy at RCPT time, so the rules move with deploys and rollbacks; never sent to a VM.
    put("_mail.json", config.mail_json());
    // Slow storage tier: the validated `[storage.slow]` set. The control plane copies it into
    // its own table at the deploy's commit point; rollbacks don't move it.
    put("_slow.json", config.slow_json().context("[storage.slow] table")?);
    // Who may read the stored files, moved likewise; but a rollback narrows by its version's copy.
    put(
        "_access.json",
        config.access_json().context("[storage] access map")?,
    );

    // Stamp each function's RESOLVED public-egress policy into its `_functions/{name}.json`
    // sidecar. Precedence (project ceiling × per-function) is collapsed HERE, host-side,
    // into one concrete `ResolvedEgress` so the agent receives exactly one immutable state
    // and never parses `jkbase.toml` nor re-derives precedence (P0-EGRESS-POLICY-HOST-
    // RESOLVED). Written before the `.wasm` is staged and before deploy-time secret
    // injection, both of which merge into (never clobber) this sidecar. It is the first
    // writer: the staged tree is fresh, and tenant content never lands in `_functions/`
    // (`ops::link_tree` refuses `_`-prefixed entries in the staged root).
    let project_ceiling = config
        .hosting
        .as_ref()
        .and_then(|h| h.function_egress.as_ref());
    for (name, f) in &config.functions {
        let resolved = resolve_egress(project_ceiling, f.egress.as_ref());
        let obj = serde_json::json!({ "egress": serde_json::to_value(&resolved)? });
        out.push((
            Path::new("_functions").join(format!("{name}.json")),
            serde_json::to_vec_pretty(&obj).context("render a function sidecar")?,
        ));
    }
    Ok(out)
}

/// Write the rendered sidecars into the staged root, each charged first.
pub(super) fn write_sidecars(
    c: &mut impl Charge,
    staged: &Path,
    sidecars: &[(PathBuf, Vec<u8>)],
) -> Result<()> {
    for (rel, bytes) in sidecars {
        ops::write_file(c, &staged.join(rel), bytes)?;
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
                let to = staged.join(format!("_site_{}", site.name));
                ops::link_tree(c, &dir, &to, LeaveOut::default())?;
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
            let out = LeaveOut {
                control: true,
                dotfiles: site.unnamed,
            };
            ops::link_tree(c, &site_dir, staged, out)?;
        }
    }
    Ok(())
}

/// The note for a deploy that serves no files where the project may expect some: `live`, the
/// deployment it replaces, serves some from its root (so the next deploy says nothing), or
/// jkbase.toml itself is at odds with that, until it is put right: `[hosting]` says how to serve
/// files and not which, or a section has a name jkbase doesn't know.
pub(super) fn no_site_note(config: &ProjectConfig, live: &Path) -> Option<String> {
    if !config.resolved_sites().is_empty() {
        return None;
    }
    // Beside the root site's files a deployment holds only the host's `_` entries.
    let had_one = std::fs::read_dir(live).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| !e.file_name().to_string_lossy().starts_with('_'))
    });
    // A `public` that made no site is a blank one.
    let configured = (config.hosting.as_ref())
        .is_some_and(|h| h.public.is_some() || h.spa.is_some() || !h.headers.is_empty());
    let unknown = config.unknown.keys().next();
    if !had_one && !configured && unknown.is_none() {
        return None;
    }
    let mut note = "this deploy serves no static files: a project that declares more than static \
                    files names the folder to serve, as `public` under `[hosting]` in jkbase.toml"
        .to_string();
    if let Some(name) = unknown {
        // The tenant's own text, on the tenant's terminal: quoted and bounded.
        let name: String = name.chars().take(40).collect();
        note.push_str(&format!(" (jkbase doesn't know its {name:?})"));
    }
    Some(note)
}
