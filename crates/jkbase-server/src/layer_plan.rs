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
use jkbase_common::config::{DbReachFacts, L4Facts, PlatformEgress};
use jkbase_common::layers::{RuntimeLayers, ServerLayers, VerityParams};

/// The platform-managed own-bucket binding credential written into each function sidecar's
/// reserved channel at deploy (see [`inject_function_secrets`]). Minted/rotated per deploy
/// by the control store; the agent signs SigV4 to the pinned storage host with it.
#[derive(Debug, Clone, Default)]
pub struct StorageBinding {
    pub access_key_id: String,
    pub secret_key: String,
}
use jkbase_orch::build_image::build_ro_ext4_from_dir;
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
pub(crate) fn is_safe_layer_filename(f: &str) -> bool {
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

/// Host-only file embedded in the metadata image holding the ordered erofs layer
/// host paths (`layer_paths`) the cold-boot fallback must attach, in the SAME order
/// as the image's `_layers.json` device map. Embedded INSIDE the image (not an
/// external sibling) so the single image rename publishes it ATOMICALLY with the
/// device map — two separate files can't be published atomically, so a sibling
/// sidecar could desync (image present, paths missing → silent device mismatch).
/// The agent never reads it (it's a host concern); a static-serve guard keeps it,
/// and the other `_`-prefixed control files, off the public surface.
const LAYER_PATHS_FILE: &str = "_layerpaths.json";

/// Read the `layer_paths` embedded in a metadata image via debugfs (no mount —
/// P0-3), or an empty vec when absent (legacy flat image / static-only project).
/// Swallows extraction errors as empty — callers that must distinguish a genuine
/// failure from "no layers" (e.g. the boot-time baselayers GC, which has to fail
/// safe) use [`try_read_layer_paths`].
pub fn read_layer_paths(metadata_image: &Path) -> Vec<PathBuf> {
    try_read_layer_paths(metadata_image).unwrap_or_default()
}

/// Like [`read_layer_paths`] but returns `Err` on a genuine extraction/parse
/// failure, distinct from `Ok(empty)` for an absent image / no-layers project. The
/// boot-time baselayers GC relies on this distinction: an unreadable layer map must
/// NOT be treated as "references nothing" (that could reap a blob still in use).
pub(crate) fn try_read_layer_paths(metadata_image: &Path) -> Result<Vec<PathBuf>> {
    if !metadata_image.exists() {
        return Ok(Vec::new());
    }
    // Unique temp dest so two reads can't race on the same path.
    let dest = metadata_image.with_extension(format!(
        "layerpaths.{}.{}.tmp",
        std::process::id(),
        BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&dest);
    // Remove the dump on EVERY return path (incl. the read/parse `?` below).
    let _cleanup = TempCleanup(vec![dest.clone()]);
    let found = jkbase_orch::build_output::dump_file(
        metadata_image,
        &format!("/{LAYER_PATHS_FILE}"),
        &dest,
        LAYER_PATHS_MAX,
    )
    .with_context(|| {
        format!(
            "extract {LAYER_PATHS_FILE} from {}",
            metadata_image.display()
        )
    })?;
    if !found {
        return Ok(Vec::new());
    }
    let bytes =
        std::fs::read(&dest).with_context(|| format!("read extracted {}", dest.display()))?;
    let v: Vec<String> = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {LAYER_PATHS_FILE} from {}", metadata_image.display()))?;
    Ok(v.into_iter().map(PathBuf::from).collect())
}

/// The most the host-written layer-path list may hold; more is a corrupt image (an error, so
/// the GC fails safe).
const LAYER_PATHS_MAX: u64 = 16 << 20;

/// Monotonic suffix so concurrent / orphaned builds use distinct temp paths.
static BUILD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Best-effort cleanup of temp build artifacts on every return path.
struct TempCleanup(Vec<PathBuf>);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_dir_all(p);
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Build the per-project metadata image: the deployment tree (manifests, routes,
/// sites, functions) **minus the erofs blobs** (those attach as drives), plus the
/// host-written `_layers.json` device map AND the host-only `_layerpaths.json`
/// attach order. Read-only ext4, built mount-free (`mkfs.ext4 -d`, P0-3). Built into
/// UNIQUE temp paths and published by a SINGLE atomic rename, so a concurrent or
/// orphaned build can never leave a half-written or stage-colliding image, and the
/// device map + attach order are always published together (no desync window).
///
/// The ergonomic default ([`ImageContent::All`]) call shape, exercised by the build-path tests;
/// the production deploy path always names an explicit [`ImageContent`], so the bin target sees no
/// non-test caller.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn build_metadata_image(
    deployment_dir: &Path,
    plan: &LayerPlan,
    secrets: &BTreeMap<String, String>,
    platform: &PlatformEgress,
    binding: Option<&StorageBinding>,
    db_reach: Option<&DbReachFacts>,
    l4_facts: Option<&L4Facts>,
    out: &Path,
) -> Result<()> {
    build_metadata_image_with(
        deployment_dir,
        plan,
        secrets,
        platform,
        binding,
        db_reach,
        l4_facts,
        out,
        ImageContent::All,
    )
}

/// [`build_metadata_image`] restricted to `content` (P2). For a dedicated project this is called
/// twice per deploy — `AppNoDb` for the app VM's image and `DbOnly` for the DB VM's — both from
/// the one canonical live tree. `db_reach` is orthogonal to `content`: the app VM of a dedicated
/// project is `AppNoDb` (no `_database.json`) yet still receives `_db_reach.json` so it can reach
/// its sibling DB VM.
#[allow(clippy::too_many_arguments)]
pub fn build_metadata_image_with(
    deployment_dir: &Path,
    plan: &LayerPlan,
    secrets: &BTreeMap<String, String>,
    platform: &PlatformEgress,
    binding: Option<&StorageBinding>,
    db_reach: Option<&DbReachFacts>,
    l4_facts: Option<&L4Facts>,
    out: &Path,
    content: ImageContent,
) -> Result<()> {
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    let base = out
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("metadata.ext4");
    let uniq = format!(
        "{base}.{}.{}",
        std::process::id(),
        BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let stage = parent.join(format!("{uniq}.stage"));
    let tmp_img = parent.join(format!("{uniq}.tmp"));
    // Removed on every return (success or error) — no leaked .stage / .tmp.
    let _cleanup = TempCleanup(vec![stage.clone(), tmp_img.clone()]);

    std::fs::create_dir_all(&stage)?;
    // Stage the deployment tree (minus the erofs blobs under `_layers/`, which attach as drives),
    // restricted to `content`: the whole tree for an app VM, or only the DB inputs for a DB VM.
    stage_deployment_tree(deployment_dir, &stage, content)?;

    // Inject the project's runtime secrets into each layered server's env — in the
    // PER-VM metadata image ONLY (the on-disk deployment artifact stays secret-free).
    // This image is rebuilt on deploy; wake/restore reuse the existing image, so the
    // injected secrets are as of the last deploy. The `_servers/*.json` files are
    // never static-servable (the agent's serve_dir fallthrough blocks `_`-prefixed
    // entries), and the agent applies PORT/HOME/HOSTNAME/PATH authoritatively, so a
    // secret can never reach those reserved vars.
    if !secrets.is_empty() {
        inject_secrets(&stage.join("_servers"), secrets)
            .context("inject project secrets into server manifests")?;
    }
    // Function sidecars always get a pass when there are secrets OR a binding credential to
    // write (the own-bucket credential must land even for a secret-less project).
    if !secrets.is_empty() || binding.is_some() {
        inject_function_secrets(&stage.join("_functions"), secrets, binding)
            .context("inject project secrets + binding into function sidecars")?;
    }

    // Bake the device map the agent reads at boot...
    write_fresh(
        &stage.join(RuntimeLayers::FILE),
        &serde_json::to_vec_pretty(&plan.runtime_layers)?,
    )?;
    // ...and the host-only attach order (read back at wake via debugfs), so both are
    // published atomically by the single image rename below.
    let paths: Vec<String> = plan
        .layer_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    write_fresh(
        &stage.join(LAYER_PATHS_FILE),
        &serde_json::to_vec_pretty(&paths)?,
    )?;

    // Host-asserted platform egress facts (`_platform.json`): the OWN object-store host
    // (Zone 1) + the platform's own public IP set (Zone 2 deny). Written LAST, into the
    // per-VM image only — overriding any same-named file a tenant might have smuggled into
    // their source tree, so this region is genuinely host-authored and tenant-unforgeable
    // (P0-EGRESS-OWN-HOST-ASSERTED). NEVER `jkbase.toml`-derived.
    write_fresh(
        &stage.join(PlatformEgress::FILE),
        &serde_json::to_vec_pretty(platform)?,
    )?;

    // Host-authored reach-plane facts (`_db_reach.json`): the per-deploy splice secret,
    // present only for a project with a managed DB. Written LAST (same reasoning as
    // `_platform.json`) so it's tenant-unforgeable, and into the per-VM image only.
    if let Some(reach) = db_reach {
        write_fresh(
            &stage.join(DbReachFacts::FILE),
            &serde_json::to_vec_pretty(reach)?,
        )?;
    }

    // Host-authored L4 ingress facts (`_l4.json`): the per-port agent-transit + guest
    // loopback ports for the agent's land-forward. Written LAST (same reasoning as
    // `_db_reach.json`) so it's tenant-unforgeable, and only for a project with `[l4.*]`.
    if let Some(l4) = l4_facts {
        write_fresh(&stage.join(L4Facts::FILE), &serde_json::to_vec_pretty(l4)?)?;
    }

    build_ro_ext4_from_dir(&stage, &tmp_img, 8)
        .with_context(|| format!("mkfs metadata image for {}", out.display()))?;

    // Publish atomically: one rename of the finished image (with both control files
    // already inside it).
    std::fs::rename(&tmp_img, out)
        .with_context(|| format!("publish metadata image {}", out.display()))?;
    Ok(())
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

/// Write `bytes` as a NEW file at `path`, replacing whatever is staged there without following
/// it (`O_CREAT|O_EXCL` never follows a symlink, so a racing re-plant fails instead).
fn write_fresh(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .with_context(|| format!("write {}", path.display()))
}

/// Stage the deployment tree into the metadata-image build dir, restricted to `content`. The
/// erofs blobs under `_layers/` are always excluded (they attach as drives). For a DB-only image
/// we copy ONLY the DB inputs — no tenant servers/routes/sites/functions, and none of a large
/// site's static content — so the DB image stays lean and the agent has no app server to start.
/// For an app-VM image we copy the whole tree, then (when the DB lives elsewhere) drop the DB
/// inputs so the app agent can't act on a `_database.json` and co-locate a second rhypedb.
fn stage_deployment_tree(deployment_dir: &Path, stage: &Path, content: ImageContent) -> Result<()> {
    match content {
        ImageContent::DbOnly => {
            let db_json = deployment_dir.join("_database.json");
            if let Some(bytes) = read_regular(&db_json).context("stage _database.json for DB VM")? {
                write_fresh(&stage.join("_database.json"), &bytes)?;
            }
            // `copy_dir_except` copies link-for-link below the root; the root itself must be a
            // real dir, or `read_dir` would follow it and copy a foreign tree into this image.
            let db_dir = deployment_dir.join("_database");
            if std::fs::symlink_metadata(&db_dir).is_ok_and(|m| m.file_type().is_symlink()) {
                anyhow::bail!("_database is a symlink — refusing to stage it");
            }
            if is_real(&db_dir, true) {
                copy_dir_except(&db_dir, &stage.join("_database"), "")
                    .context("stage _database/ for DB VM")?;
            }
        }
        ImageContent::All | ImageContent::AppNoDb => {
            copy_dir_except(deployment_dir, stage, "_layers")
                .with_context(|| format!("stage metadata from {}", deployment_dir.display()))?;
            if !content.includes_db() {
                let _ = std::fs::remove_file(stage.join("_database.json"));
                let _ = std::fs::remove_dir_all(stage.join("_database"));
            }
        }
    }
    Ok(())
}

/// Recursively copy `src` → `dst`, skipping a top-level entry named `skip_top`.
fn copy_dir_except(src: &Path, dst: &Path, skip_top: &str) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_name() == std::ffi::OsStr::new(skip_top) {
            continue;
        }
        copy_entry(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    let ft = std::fs::symlink_metadata(from)?.file_type();
    if ft.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if ft.is_symlink() {
        let target = std::fs::read_link(from)?;
        let _ = std::fs::remove_file(to);
        std::os::unix::fs::symlink(target, to)?;
    } else {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

/// Env vars the platform sets authoritatively per server (see the agent's
/// `apply_server_env`). A project secret must never override these — `PORT` would
/// break routing, `PATH`/`HOME`/`HOSTNAME` the runtime — so they are filtered out at
/// injection (defense-in-depth; the agent also re-applies them last).
const RESERVED_ENV: &[&str] = &["PORT", "HOME", "HOSTNAME", "PATH"];

/// Merge project `secrets` into every `_servers/*.json` manifest's `env`, in place on
/// the staged copy. Secrets override build-time env (e.g. `NODE_ENV`) on conflict;
/// reserved platform keys are skipped. A manifest lacking an `env` object gets one.
fn inject_secrets(servers_dir: &Path, secrets: &BTreeMap<String, String>) -> Result<()> {
    if !is_real(servers_dir, true) {
        ensure!(
            !std::fs::symlink_metadata(servers_dir).is_ok_and(|m| m.file_type().is_symlink()),
            "_servers is a symlink — refusing to inject secrets through it"
        );
        return Ok(());
    }
    for entry in std::fs::read_dir(servers_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(bytes) = read_regular(&path)? else {
            continue;
        };
        let mut manifest: serde_json::Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse server manifest {}", path.display()))?;
        let Some(obj) = manifest.as_object_mut() else {
            continue;
        };
        let env = obj.entry("env").or_insert_with(|| serde_json::json!({}));
        let Some(env) = env.as_object_mut() else {
            continue;
        };
        for (k, v) in secrets {
            // Skip reserved platform keys, and any key/value that would make the
            // agent's `Command::env` fail at spawn (a NUL anywhere, or an empty key /
            // a key containing '='). A bad secret must degrade to "that one var is
            // dropped", never abort the VM's server startup (which is shared by every
            // server in the project). The set_secret API also rejects these, but this
            // is the load-bearing guard for already-stored or future inputs.
            if RESERVED_ENV.contains(&k.as_str())
                || k.is_empty()
                || k.contains(['=', '\0', '\n', '\r'])
                || v.contains('\0')
            {
                continue;
            }
            env.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        write_fresh(&path, &serde_json::to_vec_pretty(&manifest)?)?;
    }
    Ok(())
}

/// Merge project `secrets` into each function's `_functions/{name}.json` sidecar `env`
/// (creating the sidecar if absent), for the agent's function runtime to expose to the
/// component (and wasip1) as WASI env. Like [`inject_secrets`], this writes into the
/// PER-VM metadata image staging ONLY — the on-disk artifact stays secret-free, and
/// `_functions/*.json` is never static-servable (the agent blocks `_`-prefixed entries).
///
/// Functions have no platform-reserved env (the runtime hands the component a clean env),
/// so unlike the server path there is no reserved-key filter — but the same structural
/// guards apply: a key/value that would break `WasiCtxBuilder::env` (empty key, `=` in the
/// key, or a NUL) is dropped so one bad secret never fails the whole function load.
fn inject_function_secrets(
    functions_dir: &Path,
    secrets: &BTreeMap<String, String>,
    binding: Option<&StorageBinding>,
) -> Result<()> {
    if !is_real(functions_dir, true) {
        ensure!(
            !std::fs::symlink_metadata(functions_dir).is_ok_and(|m| m.file_type().is_symlink()),
            "_functions is a symlink — refusing to inject secrets through it"
        );
        return Ok(());
    }
    for entry in std::fs::read_dir(functions_dir)? {
        let wasm = entry?.path();
        if wasm.extension().and_then(|e| e.to_str()) != Some("wasm") {
            continue;
        }
        let sidecar = wasm.with_extension("json");
        let mut manifest: serde_json::Value = match read_regular(&sidecar)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse function sidecar {}", sidecar.display()))?,
            None => serde_json::json!({}),
        };
        let Some(obj) = manifest.as_object_mut() else {
            continue;
        };
        {
            let env = obj.entry("env").or_insert_with(|| serde_json::json!({}));
            let Some(env) = env.as_object_mut() else {
                continue;
            };
            for (k, v) in secrets {
                // A key with `=`/NUL/newline, or a NUL in the value, would break
                // `WasiCtxBuilder::env`; drop just that var rather than fail the whole load.
                if k.is_empty() || k.contains(['=', '\0', '\n', '\r']) || v.contains('\0') {
                    continue;
                }
                env.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
        }
        // The own-bucket binding credential rides a RESERVED top-level field, NOT `env`
        // (P0-OBJ-RESERVED-CHANNEL): no namespace overlap with tenant secrets, and never
        // exposed to the guest's process.env (the agent reads it host-side, P0-OBJ-NOKEY).
        // Written last so it always wins over anything in the (now host-guarded) sidecar.
        if let Some(b) = binding {
            obj.insert(
                "storage_credential".to_string(),
                serde_json::json!({
                    "access_key_id": b.access_key_id,
                    "secret_key": b.secret_key,
                }),
            );
        } else {
            // No binding this deploy → ensure no stale credential lingers in the sidecar.
            obj.remove("storage_credential");
        }
        write_fresh(&sidecar, &serde_json::to_vec_pretty(&manifest)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deploy tree may carry tenant-planted symlinks (a raw tarball keeps them); staging must
    /// never write through one (cross-tenant/host overwrite as root, e.g. secrets/env into
    /// another tenant's manifest) nor read through one into the image (exfil). Activation
    /// refuses such trees; this is the backstop for trees that predate it.
    #[test]
    fn staging_never_follows_planted_symlinks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ls-symlink-{nanos}"));
        let outside = root.join("victim");
        std::fs::create_dir_all(outside.join("_database")).unwrap();
        let victim_manifest = outside.join("api.json");
        std::fs::write(&victim_manifest, br#"{"env":{}}"#).unwrap();
        std::fs::write(outside.join("_database/schema.rhype"), b"victim").unwrap();
        let secrets = BTreeMap::from([("LD_PRELOAD".to_string(), "/evil.so".to_string())]);

        // `_servers/api.json` → a victim's manifest: injection refuses, victim untouched.
        let stage = root.join("stage");
        std::fs::create_dir_all(stage.join("_servers")).unwrap();
        std::os::unix::fs::symlink(&victim_manifest, stage.join("_servers/api.json")).unwrap();
        assert!(inject_secrets(&stage.join("_servers"), &secrets).is_err());
        assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

        // `_servers` itself → a victim's dir: refused, nothing written there.
        let stage2 = root.join("stage2");
        std::fs::create_dir_all(&stage2).unwrap();
        std::os::unix::fs::symlink(&outside, stage2.join("_servers")).unwrap();
        assert!(inject_secrets(&stage2.join("_servers"), &secrets).is_err());
        assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

        // Function sidecar → a victim file: the credential is never written through it.
        let stage3 = root.join("stage3");
        std::fs::create_dir_all(stage3.join("_functions")).unwrap();
        std::fs::write(stage3.join("_functions/f.wasm"), b"\0asm").unwrap();
        std::os::unix::fs::symlink(&victim_manifest, stage3.join("_functions/f.json")).unwrap();
        assert!(inject_function_secrets(&stage3.join("_functions"), &secrets, None).is_err());
        assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

        // A host-authored file whose name a tenant planted as a symlink is REPLACED, not
        // written through.
        let planted = stage.join(PlatformEgress::FILE);
        std::os::unix::fs::symlink(&victim_manifest, &planted).unwrap();
        write_fresh(&planted, b"host").unwrap();
        assert_eq!(std::fs::read(&planted).unwrap(), b"host");
        assert!(
            !std::fs::symlink_metadata(&planted)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&victim_manifest).unwrap(), br#"{"env":{}}"#);

        // DB-VM staging: a symlinked `_database` / `_database.json` never pulls foreign
        // content into the image.
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&deploy).unwrap();
        std::os::unix::fs::symlink(outside.join("_database"), deploy.join("_database")).unwrap();
        let db_stage = root.join("db-stage");
        std::fs::create_dir_all(&db_stage).unwrap();
        assert!(stage_deployment_tree(&deploy, &db_stage, ImageContent::DbOnly).is_err());
        assert!(!db_stage.join("_database/schema.rhype").exists());
        std::fs::remove_file(deploy.join("_database")).unwrap();
        std::os::unix::fs::symlink(&victim_manifest, deploy.join("_database.json")).unwrap();
        assert!(stage_deployment_tree(&deploy, &db_stage, ImageContent::DbOnly).is_err());
        assert!(!db_stage.join("_database.json").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn safe_filename() {
        let hex = "a".repeat(64);
        assert!(is_safe_layer_filename(&format!("sha256-{hex}.erofs")));
        assert!(!is_safe_layer_filename("sha256-xyz.erofs"));
        assert!(!is_safe_layer_filename("../escape.erofs"));
        assert!(!is_safe_layer_filename(&format!("sha256-{hex}.tar")));
        assert!(!is_safe_layer_filename("sha256-/etc/passwd.erofs"));
    }

    #[test]
    fn inject_secrets_merges_env_and_filters_reserved() {
        let dir = std::env::temp_dir().join(format!("ls-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let servers = dir.join("_servers");
        std::fs::create_dir_all(&servers).unwrap();
        // A server manifest as the buildpack writes it (env = NODE_ENV only).
        std::fs::write(
            servers.join("app.json"),
            r#"{"port":3000,"cmd":["/opt/bun/bin/bun","run","start"],"env":{"NODE_ENV":"production"}}"#,
        )
        .unwrap();

        let mut secrets = BTreeMap::new();
        secrets.insert("DOMAIN".to_string(), "forumall.jkbase.app".to_string());
        secrets.insert("NODE_ENV".to_string(), "staging".to_string()); // overrides build env
        secrets.insert("PORT".to_string(), "9999".to_string()); // reserved → filtered
        secrets.insert("PATH".to_string(), "/evil".to_string()); // reserved → filtered
        secrets.insert("BAD=KEY".to_string(), "x".to_string()); // '=' in key → skipped
        secrets.insert(String::new(), "x".to_string()); // empty key → skipped
        secrets.insert("NUL_VAL".to_string(), "a\0b".to_string()); // NUL value → skipped
        secrets.insert("NUL\0KEY".to_string(), "x".to_string()); // NUL key → skipped

        inject_secrets(&servers, &secrets).unwrap();

        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(servers.join("app.json")).unwrap()).unwrap();
        let env = v["env"].as_object().unwrap();
        assert_eq!(env["DOMAIN"], "forumall.jkbase.app");
        assert_eq!(
            env["NODE_ENV"], "staging",
            "secret overrides build-time env"
        );
        assert!(!env.contains_key("PORT"), "reserved PORT must be filtered");
        assert!(!env.contains_key("PATH"), "reserved PATH must be filtered");
        // Spawn-breaking keys/values are dropped (never reach the agent's Command::env).
        assert!(!env.contains_key("BAD=KEY"), "key with '=' must be skipped");
        assert!(
            !env.contains_key("NUL_VAL"),
            "value with NUL must be skipped"
        );
        assert!(
            env.keys().all(|k| !k.is_empty() && !k.contains('\0')),
            "empty/NUL keys must be skipped"
        );
        // cmd/port preserved.
        assert_eq!(v["port"], 3000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inject_secrets_creates_env_and_noops_without_dir() {
        // Missing _servers dir is a no-op, not an error.
        let missing = std::env::temp_dir().join(format!("ls-nosrv-{}", std::process::id()));
        let mut secrets = BTreeMap::new();
        secrets.insert("X".to_string(), "y".to_string());
        inject_secrets(&missing.join("_servers"), &secrets).unwrap();

        // A manifest with no `env` gets one created.
        let dir = std::env::temp_dir().join(format!("ls-noenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let servers = dir.join("_servers");
        std::fs::create_dir_all(&servers).unwrap();
        std::fs::write(servers.join("app.json"), r#"{"port":3000,"cmd":["x"]}"#).unwrap();
        inject_secrets(&servers, &secrets).unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(servers.join("app.json")).unwrap()).unwrap();
        assert_eq!(v["env"]["X"], "y");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inject_function_secrets_creates_and_merges_sidecars() {
        let dir = std::env::temp_dir().join(format!("ls-fnsec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let functions = dir.join("_functions");
        std::fs::create_dir_all(&functions).unwrap();
        // One function with a pre-existing sidecar (runtime declared), one with none.
        std::fs::write(functions.join("api.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
        std::fs::write(functions.join("api.json"), r#"{"runtime":"wasi-http"}"#).unwrap();
        std::fs::write(functions.join("beat.wasm"), b"\0asm\x01\0\0\0").unwrap();

        let mut secrets = BTreeMap::new();
        secrets.insert("API_KEY".to_string(), "sk-live-123".to_string());
        // Functions have no reserved env, so PATH is a perfectly valid secret here.
        secrets.insert("PATH".to_string(), "/custom".to_string());
        secrets.insert("BAD=KEY".to_string(), "x".to_string()); // '=' in key → skipped
        secrets.insert("NUL_VAL".to_string(), "a\0b".to_string()); // NUL value → skipped

        let binding = StorageBinding {
            access_key_id: "JKBND-proj".into(),
            secret_key: "s3cr3t".into(),
        };
        inject_function_secrets(&functions, &secrets, Some(&binding)).unwrap();

        let api: serde_json::Value =
            serde_json::from_slice(&std::fs::read(functions.join("api.json")).unwrap()).unwrap();
        assert_eq!(api["runtime"], "wasi-http", "existing runtime preserved");
        assert_eq!(api["env"]["API_KEY"], "sk-live-123");
        assert_eq!(
            api["env"]["PATH"], "/custom",
            "no reserved filter for functions"
        );
        assert!(!api["env"].as_object().unwrap().contains_key("BAD=KEY"));
        assert!(!api["env"].as_object().unwrap().contains_key("NUL_VAL"));
        // The binding rides a reserved top-level field, NOT env (P0-OBJ-RESERVED-CHANNEL).
        assert_eq!(api["storage_credential"]["access_key_id"], "JKBND-proj");
        assert_eq!(api["storage_credential"]["secret_key"], "s3cr3t");
        assert!(
            !api["env"]
                .as_object()
                .unwrap()
                .contains_key("storage_credential")
        );

        // The function with no prior sidecar gets one created (env only; runtime → sniff).
        let beat: serde_json::Value =
            serde_json::from_slice(&std::fs::read(functions.join("beat.json")).unwrap()).unwrap();
        assert_eq!(beat["env"]["API_KEY"], "sk-live-123");
        assert!(beat.get("runtime").is_none());
        assert_eq!(beat["storage_credential"]["access_key_id"], "JKBND-proj");

        // A later deploy with NO binding clears the stale credential.
        inject_function_secrets(&functions, &secrets, None).unwrap();
        let api2: serde_json::Value =
            serde_json::from_slice(&std::fs::read(functions.join("api.json")).unwrap()).unwrap();
        assert!(
            api2.get("storage_credential").is_none(),
            "stale credential cleared when binding absent"
        );

        // Missing dir is a no-op.
        inject_function_secrets(&dir.join("_nope"), &secrets, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_nodes() {
        assert_eq!(device_node(0), "/dev/vda");
        assert_eq!(device_node(1), "/dev/vdb");
        assert_eq!(device_node(2), "/dev/vdc");
        assert_eq!(device_node(4), "/dev/vde");
    }

    #[test]
    fn filename_digest_roundtrip() {
        let hex = "b".repeat(64);
        let f = format!("sha256-{hex}.erofs");
        assert_eq!(filename_to_digest(&f), format!("sha256:{hex}"));
    }

    #[test]
    fn device_map_matches_attach_order() {
        // Fabricate a store (base + bun runtime) and a one-server deployment, then
        // assert the baked device map (`runtime_layers`) lines up with the attach
        // order (`layer_paths`) that vm.rs PUTs as vdc.. — the load-bearing contract.
        let root = std::env::temp_dir().join(format!("lp-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(store.join("x")).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&rt_f), b"rt").unwrap();
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}"}}}}}}"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
            ),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_servers/api.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
        )
        .unwrap();

        let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

        // Attach order vm.rs uses for vdc.. : [base, runtime, app].
        assert_eq!(plan.layer_paths.len(), 3);
        assert!(plan.layer_paths[0].ends_with(&base_f), "vdc = base");
        assert!(plan.layer_paths[1].ends_with(&rt_f), "vdd = runtime");
        assert!(plan.layer_paths[2].ends_with(&app_f), "vde = app");

        // The server's overlay (app:runtime:base) must name the devices the attach
        // order produces: app=vde(idx2), runtime=vdd(idx1), base=vdc(idx0).
        let s = &plan.runtime_layers.servers["api"];
        assert_eq!(s.layers, vec!["/dev/vde", "/dev/vdd", "/dev/vdc"]);

        // Cross-check: each server-layer device letter indexes back to the right
        // blob in layer_paths (device vd(c+i) ↔ layer_paths[i]).
        for dev in &s.layers {
            let letter = dev.chars().last().unwrap();
            let idx = (letter as u8 - b'c') as usize;
            assert!(idx < plan.layer_paths.len(), "{dev} maps into layer_paths");
        }

        // Data disk attaches after the 3 layers: vd(c+3) = vdf.
        assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdf"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn single_layer_for_image_self_server() {
        // An image/self server is a single self-contained App layer: no base, no
        // runtime, no platform.json dependency. The device map is [app] only, and
        // the data disk attaches right after the lone app layer.
        let root = std::env::temp_dir().join(format!("lp-self-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store"); // intentionally has NO platform.json
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();

        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(
            deploy.join("_servers/web.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#),
        )
        .unwrap();

        // No platform.json is read because there are no layered servers.
        let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

        // Exactly one blob attaches (the app), at vdc.
        assert_eq!(plan.layer_paths.len(), 1);
        assert!(plan.layer_paths[0].ends_with(&app_f), "vdc = app");

        // The overlay is a single lowerdir — the whole image rootfs.
        let s = &plan.runtime_layers.servers["web"];
        assert_eq!(s.layers, vec!["/dev/vdc"]);

        // Data disk attaches right after: vd(c+1) = vdd.
        assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdd"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_layered_and_image_self_servers() {
        // A bun (layered) server and an image/self server in one deployment: base +
        // runtime are present (the bun server needs them); the image/self server is
        // app-only; both app layers attach after the shared base/runtime.
        let root = std::env::temp_dir().join(format!("lp-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
        let api_app = format!("sha256-{}.erofs", "c".repeat(64));
        let web_app = format!("sha256-{}.erofs", "d".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&rt_f), b"rt").unwrap();
        std::fs::write(deploy.join("_layers").join(&api_app), b"api").unwrap();
        std::fs::write(deploy.join("_layers").join(&web_app), b"web").unwrap();
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}"}}}}}}"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
            ),
        )
        .unwrap();
        // Sorted by name: api (bun) then web (image/self).
        std::fs::write(
            deploy.join("_servers/api.json"),
            format!(r#"{{"app_layer":"{api_app}","runtime":"bun","port":3000}}"#),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_servers/web.json"),
            format!(r#"{{"app_layer":"{web_app}","runtime":"image/self","port":8080}}"#),
        )
        .unwrap();

        let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

        // Attach order: base(vdc), bun-rt(vdd), api-app(vde), web-app(vdf).
        assert_eq!(plan.layer_paths.len(), 4);
        assert!(plan.layer_paths[0].ends_with(&base_f));
        assert!(plan.layer_paths[1].ends_with(&rt_f));
        assert!(plan.layer_paths[2].ends_with(&api_app));
        assert!(plan.layer_paths[3].ends_with(&web_app));

        // api stacks app:runtime:base; web is app-only.
        assert_eq!(
            plan.runtime_layers.servers["api"].layers,
            vec!["/dev/vde", "/dev/vdd", "/dev/vdc"]
        );
        assert_eq!(plan.runtime_layers.servers["web"].layers, vec!["/dev/vdf"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verity_params_propagate_to_device_map() {
        // platform.json carrying dm-verity params on base + runtime must surface in the
        // baked `_layers.json` verity map, keyed by the SAME device the overlay stack
        // references. The per-tenant app layer carries no verity entry (mounted directly).
        let root = std::env::temp_dir().join(format!("lp-verity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let rt_f = format!("sha256-{}.erofs", "b".repeat(64));
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&rt_f), b"rt").unwrap();
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();

        let base_root = "1".repeat(64);
        let rt_root = "2".repeat(64);
        let salt = "ab".repeat(32);
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}","verity":{{"root_hash":"{br}","salt":"{s}","data_size":8192}}}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{rt_f}","verity":{{"root_hash":"{rr}","salt":"{s}","data_size":4096}}}}}}}}"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
                br = base_root,
                rr = rt_root,
                s = salt,
            ),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_servers/api.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
        )
        .unwrap();

        let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

        // Attach order [base(vdc), runtime(vdd), app(vde)] ⇒ verity keyed by vdc/vdd only.
        let verity = &plan.runtime_layers.verity;
        assert_eq!(
            verity.len(),
            2,
            "base + runtime have verity; the app layer does not"
        );
        assert_eq!(verity["/dev/vdc"].root_hash, base_root);
        assert_eq!(verity["/dev/vdc"].data_size, 8192);
        assert_eq!(verity["/dev/vdd"].root_hash, rt_root);
        assert_eq!(verity["/dev/vdd"].data_size, 4096);
        assert!(
            !verity.contains_key("/dev/vde"),
            "app layer mounts directly (no verity)"
        );

        // Every verity key must be a device the server overlay actually stacks.
        let stacked: std::collections::BTreeSet<&str> = plan.runtime_layers.servers["api"]
            .layers
            .iter()
            .map(|s| s.as_str())
            .collect();
        for dev in verity.keys() {
            assert!(
                stacked.contains(dev.as_str()),
                "{dev} must be in the overlay stack"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_self_has_no_verity_map() {
        // A self-contained image/self deployment reads no platform.json and so the baked
        // device map carries no verity entries — the single app layer mounts directly.
        let root = std::env::temp_dir().join(format!("lp-self-noverity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(
            deploy.join("_servers/web.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#),
        )
        .unwrap();
        let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();
        assert!(plan.runtime_layers.verity.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tenant app layer is attached to the VM BY PATH, and its sha256 is checked only against
    /// the tenant-declared digest — so a `_layers/<blob>` symlink would hand the guest any host
    /// file whose name/digest it can guess (e.g. another tenant's content-addressed layer).
    /// Likewise a symlinked server manifest must not be read.
    #[test]
    fn symlinked_app_layer_or_manifest_is_refused() {
        let root = std::env::temp_dir().join(format!("lp-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        let victim = root.join("victim");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();
        let app_f = format!("sha256-{}.erofs", "d".repeat(64));
        std::fs::write(victim.join(&app_f), b"victim layer").unwrap();
        std::os::unix::fs::symlink(victim.join(&app_f), deploy.join("_layers").join(&app_f))
            .unwrap();
        let manifest = format!(r#"{{"app_layer":"{app_f}","runtime":"image/self","port":8080}}"#);
        std::fs::write(deploy.join("_servers/web.json"), &manifest).unwrap();
        let err = compute_layer_plan(&deploy, &store, false, false).unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");

        // Manifest itself symlinked (layer real): refused too.
        std::fs::remove_file(deploy.join("_layers").join(&app_f)).unwrap();
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(victim.join("web.json"), &manifest).unwrap();
        std::fs::remove_file(deploy.join("_servers/web.json")).unwrap();
        std::os::unix::fs::symlink(victim.join("web.json"), deploy.join("_servers/web.json"))
            .unwrap();
        assert!(compute_layer_plan(&deploy, &store, false, false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_plan_for_no_servers() {
        let dir = std::env::temp_dir().join(format!("lp-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("_servers")).unwrap();
        let plan = compute_layer_plan(&dir, &dir, false, false).unwrap();
        assert!(plan.layer_paths.is_empty());
        assert!(plan.runtime_layers.servers.is_empty());
        assert!(plan.runtime_layers.data_device.is_none());

        let plan = compute_layer_plan(&dir, &dir, true, false).unwrap();
        assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vdc"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn database_only_attaches_rhypedb_over_base() {
        // A DB-only project (no tenant servers) with a baked _database.json attaches
        // base + the shared rhypedb runtime; the DB overlay is rhypedb:base (no app
        // layer), it is NOT in the tenant `servers` map, and the data disk lands after.
        let root = std::env::temp_dir().join(format!("lp-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
                a = "a".repeat(64),
                e = "e".repeat(64),
            ),
        )
        .unwrap();
        // The host-baked DB marker — presence is the trigger (contents not read here).
        std::fs::write(
            deploy.join("_database.json"),
            r#"{"engine":"rhypedb","schema":"schema.rhype"}"#,
        )
        .unwrap();

        let plan = compute_layer_plan(&deploy, &store, true, false).unwrap();

        // Attach order: base(vdc), rhypedb-runtime(vdd).
        assert_eq!(plan.layer_paths.len(), 2);
        assert!(plan.layer_paths[0].ends_with(&base_f), "vdc = base");
        assert!(
            plan.layer_paths[1].ends_with(&rh_f),
            "vdd = rhypedb runtime"
        );

        // DB overlay = rhypedb:base; the DB is NOT a tenant server.
        let db = plan
            .runtime_layers
            .database
            .as_ref()
            .expect("database overlay present");
        assert_eq!(db.layers, vec!["/dev/vdd", "/dev/vdc"]);
        assert!(
            plan.runtime_layers.servers.is_empty(),
            "DB is not a tenant server"
        );

        // Data disk attaches after the 2 layers: vd(c+2) = vde.
        assert_eq!(plan.runtime_layers.data_device.as_deref(), Some("/dev/vde"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn database_alongside_a_bun_server() {
        // DB + a bun server share the base; both the bun and rhypedb runtimes attach.
        let root = std::env::temp_dir().join(format!("lp-db-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
        let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&bun_f), b"bun").unwrap();
        std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{bun_f}"}},"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
                e = "e".repeat(64),
            ),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_servers/api.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_database.json"),
            r#"{"engine":"rhypedb","schema":"s.rhype"}"#,
        )
        .unwrap();

        let plan = compute_layer_plan(&deploy, &store, false, false).unwrap();

        // Runtimes sorted bun,rhypedb. Order: base(vdc), bun(vdd), rhypedb(vde), app(vdf).
        assert_eq!(plan.layer_paths.len(), 4);
        assert!(plan.layer_paths[0].ends_with(&base_f));
        assert!(plan.layer_paths[1].ends_with(&bun_f));
        assert!(plan.layer_paths[2].ends_with(&rh_f));
        assert!(plan.layer_paths[3].ends_with(&app_f));

        // bun server overlay app:bun:base; DB overlay rhypedb:base.
        assert_eq!(
            plan.runtime_layers.servers["api"].layers,
            vec!["/dev/vdf", "/dev/vdd", "/dev/vdc"]
        );
        assert_eq!(
            plan.runtime_layers.database.as_ref().unwrap().layers,
            vec!["/dev/vde", "/dev/vdc"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Build a bun-server + managed-DB deployment fixture, returning (root, store, deploy).
    #[cfg(test)]
    fn bun_plus_db_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("lp-content-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("store");
        let deploy = root.join("deploy");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(deploy.join("_servers")).unwrap();
        std::fs::create_dir_all(deploy.join("_layers")).unwrap();
        std::fs::create_dir_all(deploy.join("_database")).unwrap();

        let base_f = format!("sha256-{}.erofs", "a".repeat(64));
        let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
        let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        std::fs::write(store.join(&base_f), b"base").unwrap();
        std::fs::write(store.join(&bun_f), b"bun").unwrap();
        std::fs::write(store.join(&rh_f), b"rhypedb").unwrap();
        std::fs::write(deploy.join("_layers").join(&app_f), b"app").unwrap();
        std::fs::write(
            store.join("platform.json"),
            format!(
                r#"{{"base":{{"digest":"sha256:{a}","file":"{base_f}"}},"runtimes":{{"bun":{{"digest":"sha256:{b}","file":"{bun_f}"}},"rhypedb":{{"digest":"sha256:{e}","file":"{rh_f}"}}}}}}"#,
                a = "a".repeat(64),
                b = "b".repeat(64),
                e = "e".repeat(64),
            ),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_servers/api.json"),
            format!(r#"{{"app_layer":"{app_f}","runtime":"bun","port":3000}}"#),
        )
        .unwrap();
        std::fs::write(
            deploy.join("_database.json"),
            r#"{"engine":"rhypedb","schema":"_database/schema.rhype","tier":"dedicated"}"#,
        )
        .unwrap();
        std::fs::write(deploy.join("_database/schema.rhype"), b"type T { n: String }").unwrap();
        (root, store, deploy)
    }

    #[test]
    fn app_no_db_content_drops_the_managed_db_overlay() {
        // A dedicated project's APP VM: bun server present, but NO rhypedb overlay / runtime — so
        // the app agent can never co-locate a second rhypedb over the DB VM's data disk.
        let (root, store, deploy) = bun_plus_db_fixture("appnodb");
        let plan =
            compute_layer_plan_with(&deploy, &store, false, false, ImageContent::AppNoDb).unwrap();

        assert!(
            plan.runtime_layers.database.is_none(),
            "AppNoDb must NOT attach the managed-DB overlay"
        );
        assert!(
            plan.runtime_layers.servers.contains_key("api"),
            "the app server is still present"
        );
        // base(vdc) + bun(vdd) + app(vde) only — the rhypedb runtime blob is absent.
        assert_eq!(plan.layer_paths.len(), 3, "no rhypedb runtime layer");
        let rh_f = format!("sha256-{}.erofs", "e".repeat(64));
        assert!(
            !plan.layer_paths.iter().any(|p| p.ends_with(&rh_f)),
            "rhypedb runtime must not be attached to the app VM"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn db_only_content_drops_the_app_servers() {
        // The dedicated DB VM: rhypedb overlay present, and NO tenant server (even though a bun
        // server exists in the tree) — the agent runs only rhypedb.
        let (root, store, deploy) = bun_plus_db_fixture("dbonly");
        let plan =
            compute_layer_plan_with(&deploy, &store, true, false, ImageContent::DbOnly).unwrap();

        assert!(
            plan.runtime_layers.servers.is_empty(),
            "DbOnly must NOT attach any tenant server"
        );
        let db = plan
            .runtime_layers
            .database
            .as_ref()
            .expect("DbOnly attaches the managed-DB overlay");
        // Only base + rhypedb attach (no bun runtime, no app layer): base(vdc), rhypedb(vdd).
        assert_eq!(plan.layer_paths.len(), 2, "only base + rhypedb");
        assert_eq!(db.layers, vec!["/dev/vdd", "/dev/vdc"]);
        let bun_f = format!("sha256-{}.erofs", "b".repeat(64));
        let app_f = format!("sha256-{}.erofs", "c".repeat(64));
        assert!(
            !plan.layer_paths.iter().any(|p| p.ends_with(&bun_f) || p.ends_with(&app_f)),
            "no app runtime/app layer in the DB image"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
