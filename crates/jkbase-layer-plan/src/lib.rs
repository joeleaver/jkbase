//! Host-side layered-runtime wiring: resolve a deployment's erofs layer blobs and
//! build the per-project **metadata** image the runtime VM boots with.
//!
//! A layered server's root is an overlay of `lowerdir=app:runtime:base`:
//! `base` is the shared Wolfi/glibc platform layer (`baselayers/platform.json`),
//! `runtime` the shared per-language runtime layer (e.g. bun) from the same store,
//! and `app` the per-server tenant layer — built in the build VM and dumped to
//! `deployments/v{N}/_layers/sha256-<hex>.erofs`.
//!
//! [`compute_layer_plan`] resolves these to host blob paths (verifying sha256 — all
//! tenants are untrusted) and computes the Firecracker device assignment that
//! [`crate::`]`vm` attaches (rootfs=vda, metadata=vdb, layers=vdc.., data last).
//! [`build_metadata_image`] bakes the resulting `_layers.json` device map plus the
//! deployment's manifests/static-sites/functions into a read-only ext4 image (no
//! mount, no root — `mkfs.ext4 -d`, threat-model P0-3).

use anyhow::{Context, Result, ensure};
use jkbase_common::layers::{RuntimeLayers, ServerLayers, VerityParams};

/// The platform-managed own-bucket binding credential written into each function sidecar's
/// reserved channel at deploy (see [`inject_function_secrets`]). Minted/rotated per deploy
/// by the control store; the agent signs SigV4 to the pinned storage host with it.
#[derive(Debug, Clone, Default)]
pub struct StorageBinding {
    pub access_key_id: String,
    pub secret_key: String,
}
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The resolved attach order + the device map the agent reads.
#[derive(Debug, Clone)]
pub struct LayerPlan {
    /// erofs blob host paths to attach RO as `vdc..`, in this exact order
    /// (base, distinct runtimes, per-server apps).
    pub layer_paths: Vec<PathBuf>,
    /// The host→agent device map baked into the metadata image as `_layers.json`.
    pub runtime_layers: RuntimeLayers,
}

impl LayerPlan {
    /// A plan with no layers (static/function-only project), optionally with a data
    /// disk at the first post-metadata slot.
    pub fn empty(has_data_disk: bool) -> Self {
        let mut rl = RuntimeLayers::new();
        if has_data_disk {
            rl.data_device = Some(device_node(2));
        }
        Self {
            layer_paths: Vec::new(),
            runtime_layers: rl,
        }
    }
}

/// `platform.json` shape (subset we consume): the shared base + per-language runtime
/// layer descriptors in `baselayers/`.
#[derive(Debug, Deserialize)]
struct PlatformManifest {
    base: LayerDesc,
    #[serde(default)]
    runtimes: BTreeMap<String, LayerDesc>,
}

#[derive(Debug, Deserialize)]
struct LayerDesc {
    digest: String,
    file: String,
    /// dm-verity parameters for this shared layer's blob, present when the build
    /// appended a hash tree (the base + per-language runtimes — a poisoned shared layer
    /// would hit every tenant). Absent ⇒ no tree; the agent mounts the layer directly
    /// (it remains host-sha256-verified at attach via `digest`).
    #[serde(default)]
    verity: Option<VerityParams>,
}

/// The layer-relevant fields the build orchestrator augments each server manifest
/// with. The runtime agent's `ServerManifest` ignores them (extra fields).
#[derive(Debug, Deserialize)]
struct ServerLayerInfo {
    #[serde(default)]
    app_layer: Option<String>,
    #[serde(default)]
    app_digest: Option<String>,
    #[serde(default)]
    runtime: Option<String>,
}

struct BlobRef {
    path: PathBuf,
    digest: String,
    /// dm-verity params for this blob — `Some` only for the shared base/runtime layers
    /// (carried through to `_layers.json`); `None` for per-tenant app and image/self
    /// layers, which the agent mounts directly.
    verity: Option<VerityParams>,
}

/// Sentinel `runtime` value marking a server whose App layer is a self-contained
/// rootfs (the `builder = "dockerfile"` escape hatch). Such a server runs as a
/// SINGLE overlay lowerdir with no shared base/runtime beneath it — it carries its
/// own libc, init, and entrypoint. The build orchestrator stamps this into the
/// server manifest's `runtime` field; the agent keys non-clobbering env on it.
pub const IMAGE_SELF_RUNTIME: &str = "image/self";

/// Whether a server's App layer is self-contained (single-layer image/self mode).
fn is_self_contained(s: &ServerLayerInfo) -> bool {
    s.runtime.as_deref() == Some(IMAGE_SELF_RUNTIME)
}

/// `platform.json` `runtimes` key for the shared RhypeDB server-binary layer. A
/// project that declares `[database]` (detected by a baked `_database.json`) attaches
/// this runtime over the platform base — `lowerdir=rhypedb:base`, no per-tenant app
/// layer — and the agent runs it as a dedicated loopback-only supervised process.
pub const RHYPEDB_RUNTIME: &str = "rhypedb";

/// Guest device node for the i-th virtio-blk drive (PUT order): 0→vda, 1→vdb, ….
/// Single-letter only (vda..vdz); the caller bounds the layer count so this never
/// overflows.
fn device_node(i: usize) -> String {
    debug_assert!(i < 26, "device index {i} exceeds vdz");
    format!("/dev/vd{}", (b'a' + (i as u8 % 26)) as char)
}

/// `sha256-<64hex>.erofs`, no path separators — the filename becomes a dest path.
pub fn is_safe_layer_filename(f: &str) -> bool {
    const PRE: &str = "sha256-";
    const SUF: &str = ".erofs";
    f.len() == PRE.len() + 64 + SUF.len()
        && f.starts_with(PRE)
        && f.ends_with(SUF)
        && f[PRE.len()..f.len() - SUF.len()]
            .chars()
            .all(|c| c.is_ascii_hexdigit())
}

fn filename_to_digest(f: &str) -> String {
    let hex = f
        .strip_prefix("sha256-")
        .and_then(|s| s.strip_suffix(".erofs"))
        .unwrap_or(f);
    format!("sha256:{hex}")
}

fn sha256_hex(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut f, &mut hasher).with_context(|| format!("hash {}", path.display()))?;
    let out = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    Ok(s)
}

fn read_platform(store_dir: &Path) -> Result<PlatformManifest> {
    let path = store_dir.join("platform.json");
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read layer store manifest {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

/// Resolve a deployment's layered servers into an ordered list of erofs blob paths
/// to attach plus the per-server device map. `has_data_disk` reserves the post-layer
/// device for the (RW) data disk. When `verify`, every blob's sha256 is checked
/// against its digest before it can be attached to a tenant VM (do this on cold-boot
/// deploy; skip it on wake, where the blobs were already verified and are immutable).
///
/// A deployment with no layered servers (static/function-only) yields an empty plan.
/// Which parts of a project's deployment a per-VM image/plan includes (P2 dedicated DB VM).
/// A co-located project's app VM is [`ImageContent::All`]; a dedicated project splits into an
/// [`ImageContent::AppNoDb`] app VM (no rhypedb overlay / `_database.json`) and an
/// [`ImageContent::DbOnly`] DB VM (rhypedb overlay + the DB inputs, no tenant servers). See
/// `docs/managed-rhypedb-p2-design.md` §7.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageContent {
    /// App + co-located DB — the v1/GA shape (the unchanged default).
    All,
    /// The app VM of a dedicated project: app layers/files, but the DB lives in a sibling VM — no
    /// rhypedb overlay and no `_database.json` in the image, so the app agent can't start a
    /// SECOND rhypedb over the same data disk (split-brain).
    AppNoDb,
    /// The dedicated DB VM: the rhypedb overlay + the DB inputs (`_database.json`, `_database/`)
    /// ONLY — no tenant servers/routes/sites/functions (so the agent runs rhypedb and nothing
    /// else, and big site content never lands in the DB image).
    DbOnly,
}

impl ImageContent {
    /// Whether app layers + app files (servers/routes/sites/functions/secrets) are included.
    fn includes_app(self) -> bool {
        matches!(self, ImageContent::All | ImageContent::AppNoDb)
    }
    /// Whether the managed-DB overlay + `_database.json`/`_database/` are included.
    fn includes_db(self) -> bool {
        matches!(self, ImageContent::All | ImageContent::DbOnly)
    }
}

/// [`compute_layer_plan_with`] with the default [`ImageContent::All`] (app + co-located DB). The
/// ergonomic default call shape, exercised by the build-path tests; the production deploy path
/// always names an explicit [`ImageContent`], so the bin target sees no non-test caller.
#[allow(dead_code)]
pub fn compute_layer_plan(
    deployment_dir: &Path,
    store_dir: &Path,
    has_data_disk: bool,
    verify: bool,
) -> Result<LayerPlan> {
    compute_layer_plan_with(
        deployment_dir,
        store_dir,
        has_data_disk,
        verify,
        ImageContent::All,
    )
}

/// Resolve the erofs layer plan for one per-VM image, restricted to `content`. For a dedicated
/// project this is called twice per deploy: once `AppNoDb` (the app VM) and once `DbOnly` (the DB
/// VM), both from the same canonical `hosting/<id>/live` tree.
pub fn compute_layer_plan_with(
    deployment_dir: &Path,
    store_dir: &Path,
    has_data_disk: bool,
    verify: bool,
    content: ImageContent,
) -> Result<LayerPlan> {
    // Gather layered servers (skipped for a DB-only image), sorted by name for a deterministic
    // device assignment (so cold-boot deploy and wake agree on the same `_layers.json`).
    let servers_dir = deployment_dir.join("_servers");
    let mut servers: Vec<(String, ServerLayerInfo)> = Vec::new();
    if content.includes_app() && is_real(&servers_dir, true) {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&servers_dir)
            .with_context(|| format!("read {}", servers_dir.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        for p in paths {
            let name = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let Some(bytes) = read_regular(&p)? else {
                continue;
            };
            let info: ServerLayerInfo = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse server manifest {}", p.display()))?;
            if info.app_layer.is_some() {
                servers.push((name, info));
            }
        }
    }

    // The managed DB (RhypeDB), if declared, is driven by a host-baked `_database.json`
    // (NOT a `_servers/*.json` entry — the DB is not a tenant server). It attaches the
    // shared rhypedb runtime layer over the platform base even for a DB-only project
    // (no tenant servers at all).
    let has_db = content.includes_db() && is_real(&deployment_dir.join("_database.json"), false);

    if servers.is_empty() && !has_db {
        return Ok(LayerPlan::empty(has_data_disk));
    }

    // Self-contained "image/self" servers (the dockerfile escape hatch) are a single
    // App layer that IS the whole rootfs — its own libc/init/entrypoint — so they
    // skip the shared base + per-language runtime layers entirely. Layered servers
    // (bun &c.) stack `app:runtime:base`; the managed DB stacks `rhypedb:base`. Both
    // need the shared platform base+runtime store.
    let any_layered = has_db || servers.iter().any(|(_, s)| !is_self_contained(s));

    // Only read/require the platform base+runtime store when a layered server needs
    // it — an all-image/self deployment has no platform dependency at all.
    let platform = if any_layered {
        Some(read_platform(store_dir)?)
    } else {
        None
    };

    // Ordered, deduplicated blob list: base, distinct runtimes (sorted), apps.
    let mut order: Vec<BlobRef> = Vec::new();
    let mut runtime_idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut app_idx: BTreeMap<String, usize> = BTreeMap::new();

    let mut base_dev_idx: Option<usize> = None;
    if let Some(platform) = &platform {
        base_dev_idx = Some(order.len());
        order.push(BlobRef {
            path: store_dir.join(&platform.base.file),
            digest: platform.base.digest.clone(),
            verity: platform.base.verity.clone(),
        });

        // Runtimes are keyed only by LAYERED servers' languages — an image/self
        // server's `runtime` sentinel must never be looked up as a platform runtime.
        let mut langs: Vec<String> = servers
            .iter()
            .filter(|(_, s)| !is_self_contained(s))
            .map(|(_, s)| s.runtime.clone().unwrap_or_else(|| "bun".to_string()))
            .collect();
        // The managed DB attaches the shared rhypedb runtime layer (deduped with any
        // tenant runtime of the same name, though tenants never use it).
        if has_db {
            langs.push(RHYPEDB_RUNTIME.to_string());
        }
        langs.sort();
        langs.dedup();
        for lang in &langs {
            let desc = platform.runtimes.get(lang).ok_or_else(|| {
                anyhow::anyhow!("no platform runtime layer for language '{lang}'")
            })?;
            runtime_idx.insert(lang.clone(), order.len());
            order.push(BlobRef {
                path: store_dir.join(&desc.file),
                digest: desc.digest.clone(),
                verity: desc.verity.clone(),
            });
        }
    }

    for (name, s) in &servers {
        let file = s.app_layer.as_ref().expect("filtered to Some above");
        ensure!(
            is_safe_layer_filename(file),
            "unsafe app layer filename {file:?} for server '{name}'"
        );
        let digest = s
            .app_digest
            .clone()
            .unwrap_or_else(|| filename_to_digest(file));
        // The blob is attached as a VM drive by path: a symlink would hand the guest whatever
        // host file it names (sha256 verification only checks the TENANT-declared digest).
        let blob = deployment_dir.join("_layers").join(file);
        ensure!(
            !std::fs::symlink_metadata(&blob).is_ok_and(|m| m.file_type().is_symlink())
                && !std::fs::symlink_metadata(deployment_dir.join("_layers"))
                    .is_ok_and(|m| m.file_type().is_symlink()),
            "app layer {file:?} for server '{name}' is a symlink — refusing"
        );
        app_idx.insert(name.clone(), order.len());
        order.push(BlobRef {
            path: blob,
            digest,
            // Per-tenant app layer: self-affecting, host-sha256-verified at attach, no
            // verity tree → mounted directly by the agent.
            verity: None,
        });
    }

    // Bound the device assignment to single-letter nodes (vda..vdz): rootfs(0),
    // metadata(1), the blobs, then the data disk.
    let needed = 2 + order.len() + usize::from(has_data_disk);
    ensure!(
        needed <= 26,
        "deployment needs {needed} virtio drives (>26); too many layers for single-letter device nodes"
    );

    // Resolve + verify, building the attach order.
    let mut layer_paths = Vec::with_capacity(order.len());
    for b in &order {
        ensure!(b.path.exists(), "layer blob missing: {}", b.path.display());
        if verify {
            let want = b.digest.strip_prefix("sha256:").unwrap_or(&b.digest);
            let got = sha256_hex(&b.path)?;
            ensure!(
                got.eq_ignore_ascii_case(want),
                "layer digest mismatch for {}: want {want}, got {got}",
                b.path.display()
            );
        }
        layer_paths.push(b.path.clone());
    }

    // Device map: blob order_idx → vd[c+order_idx] (rootfs=vda, metadata=vdb).
    let dev = |order_idx: usize| device_node(2 + order_idx);
    let mut runtime_layers = RuntimeLayers::new();
    for (name, s) in &servers {
        let app_dev = dev(app_idx[name]);
        let layers = if is_self_contained(s) {
            // Single self-contained lowerdir — the image is the whole tree.
            vec![app_dev]
        } else {
            // overlay lowerdir order: app first, base last.
            let lang = s.runtime.clone().unwrap_or_else(|| "bun".to_string());
            let runtime_dev = dev(runtime_idx[&lang]);
            let base_dev = dev(base_dev_idx.expect("layered server requires a base layer"));
            vec![app_dev, runtime_dev, base_dev]
        };
        runtime_layers
            .servers
            .insert(name.clone(), ServerLayers { layers });
    }
    // Carry the shared layers' dm-verity params into the device map, keyed by the SAME
    // device strings the server overlay stacks reference (the agent activates a verity
    // mapping for any device present here and mounts erofs from it, fail-closed). Only
    // base + runtime blobs carry params; app/image-self blobs are absent → mounted
    // directly. `order` is the attach order, so blob i lands on device vd(c+i) = dev(i).
    for (i, b) in order.iter().enumerate() {
        if let Some(v) = &b.verity {
            runtime_layers.verity.insert(dev(i), v.clone());
        }
    }
    // The managed DB's overlay: `lowerdir=rhypedb-runtime:base` (no per-tenant app
    // layer). Both devices are already in the attach order (base + the rhypedb runtime
    // pushed into `langs` above), and any verity params on them were recorded by the
    // loop above keyed by the same device strings.
    if has_db {
        let runtime_dev = dev(runtime_idx[RHYPEDB_RUNTIME]);
        let base_dev = dev(base_dev_idx.expect("managed DB requires a platform base layer"));
        runtime_layers.database = Some(ServerLayers {
            layers: vec![runtime_dev, base_dev],
        });
    }
    if has_data_disk {
        runtime_layers.data_device = Some(device_node(2 + layer_paths.len()));
    }

    Ok(LayerPlan {
        layer_paths,
        runtime_layers,
    })
}

/// A deployment tree is tenant-shaped (a raw `POST /deploy` tarball is unpacked as-is, and tar
/// keeps symlinks with ANY target), and staging copies it link-for-link. So every host read of a
/// tree/stage path goes through [`read_regular`] and every host write through [`write_fresh`]:
/// a planted symlink must never aim a root-privileged read (exfil into the image) or write
/// (cross-tenant/host overwrite) outside the tree. The control plane refuses such trees at
/// activation; this is the backstop for trees that predate that check.
fn is_real(path: &Path, want_dir: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        let ft = m.file_type();
        !ft.is_symlink() && if want_dir { ft.is_dir() } else { ft.is_file() }
    })
}

/// Read `path` only if it is a regular file — never through a symlink. `Ok(None)` when absent.
fn read_regular(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
        Ok(m) if m.file_type().is_file() => Ok(Some(std::fs::read(path)?)),
        Ok(_) => anyhow::bail!(
            "{} is not a regular file (symlink?) — refusing",
            path.display()
        ),
    }
}

mod mail;
mod mail_source;
mod metadata;
#[cfg(any(test, feature = "test-support"))]
pub use mail::store::{store as mail_layer_store, write as mail_image_from_store};
pub use mail::{
    mail_facts_of, mail_plan, newer_mail_layers, plan_of_image as mail_plan_of, sweep_mail_temp,
    write_mail_image, write_new_mail_image,
};
pub use mail_source::{SourceOffer, source_page};
#[cfg(any(test, feature = "test-support"))]
pub use metadata::build_metadata_image;
pub use metadata::try_read_layer_paths;
pub use metadata::{build_metadata_image_with, read_layer_paths};

#[cfg(test)]
mod tests;
