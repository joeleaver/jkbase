//! The managed database (RhypeDB) as a supervised server: its reserved name, meta/restore
//! volumes, the engine manifest (env + mounts) and the start/restore lifecycle on the supervisor.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::info;

use super::spawn::spawn_server_layered;
use super::{ContainerSupervisor, ManagedServer, ServerManifest, VolumeMount};

/// Reserved supervised-server name of the managed database. It is loopback-only and must
/// NEVER be reachable via a tenant route: `get_server_for_route` excludes it, and the host
/// fences the name from `[routes.*]`/server/site names at deploy (validate_manifest).
pub(crate) const DB_SERVER_NAME: &str = "rhypedb";

/// Agent-visible source of the DB's meta volume, bind-mounted to `/etc/rhypedb` inside the DB
/// server's namespace. `start_database` seeds the host-baked `schema.rhype` (+ optional
/// `rules.rhype` and the per-project `jwks.json`) here before the bind; `db_manifest` probes it
/// to decide whether to point the engine at the P4 rules/JWKS. Persistent (on the data disk), so
/// stale files from a prior deploy must be cleared, not merely overwritten.
const RHYPEDB_META_DIR: &str = "/mnt/data/volumes/rhypedb-meta";

/// Host-side path where a restore snapshot is staged (guest-written; the host never touches
/// it — [RB5]). Bound into the DB's namespace as `/restore` and pointed at by
/// `RHYPEDB_RESTORE_FROM=/restore/snapshot` when its `MANIFEST.json` is present. A complete
/// untar renames into place atomically, so a partial/interrupted restore is never visible.
const RHYPEDB_RESTORE_STAGING: &str = "/mnt/data/volumes/rhypedb-restore/snapshot";

/// Server-side embeddings (`@vectorize` text, text `.similar`): the engine is built with
/// rhypedb's `onnx-dynamic` feature and finds everything it needs in the shared rhypedb layer
/// (tools/build-base-layer.sh `bake_rhypedb_layer`; pins in tools/rhypedb-embed-assets.json —
/// keep these paths in step with both). Inert on an older ONNX-free engine, which reads none
/// of them.
///
/// The ONNX Runtime shared library the `ort` crate dlopens on the first embed.
const ORT_DYLIB_PATH: &str = "/opt/rhypedb/lib/libonnxruntime.so";
/// fastembed's model cache: a hugging-face hub cache layout baked read-only into the layer,
/// which hf-hub serves from WITHOUT any network call when the pinned revision is present.
const EMBED_MODEL_CACHE_DIR: &str = "/opt/rhypedb/models";
/// Where hf-hub would fetch a model the layer does NOT carry. Port 0 can never be listened on,
/// so such a fetch fails at once (a clear "embedding model unavailable" from the engine) rather
/// than reaching the internet from a tenant VM — or a listener a tenant process could put on
/// any real loopback port to serve the engine a model of its choosing.
const EMBED_MODEL_DOWNLOAD_ENDPOINT: &str = "http://127.0.0.1:0";

/// The engine's embedding env (see [`ORT_DYLIB_PATH`]).
fn embedding_env() -> [(&'static str, &'static str); 3] {
    [
        ("ORT_DYLIB_PATH", ORT_DYLIB_PATH),
        ("FASTEMBED_CACHE_DIR", EMBED_MODEL_CACHE_DIR),
        ("HF_ENDPOINT", EMBED_MODEL_DOWNLOAD_ENDPOINT),
    ]
}

/// True if `dir` holds a COMPLETE rhypedb snapshot: a parseable `MANIFEST.json` plus every
/// load-bearing file it vouches for (each listed SST under `sst/`, `wal.log`, `schema.rhype`).
/// Used to gate restore-on-boot ([RB5]/[RB8]): a truncated/incomplete staged snapshot (missing
/// SSTs) would make rhypedb fail-closed on open and, left armed, crash-loop the DB across
/// reboots — so we only arm `RHYPEDB_RESTORE_FROM` when the snapshot is provably complete.
pub(crate) fn snapshot_is_complete(dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(dir.join("MANIFEST.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    if !dir.join("wal.log").is_file() || !dir.join("schema.rhype").is_file() {
        return false;
    }
    if let Some(ssts) = v.get("ssts").and_then(|s| s.as_array()) {
        for s in ssts.iter().filter_map(|x| x.as_str()) {
            // Reject a traversal / non-plain name (rhypedb's restore refuses it, so arming a
            // restore for it would just brick the boot). A legit sst name is a plain filename.
            if s.is_empty() || s.contains('/') || s.contains('\\') || s == "." || s == ".." {
                return false;
            }
            if !dir.join("sst").join(s).is_file() {
                return false;
            }
        }
    }
    true
}

/// Build the managed-DB server manifest. Injects the per-deploy `RHYPEDB_ADMIN_TOKEN` (host-
/// only, from the reserved channel — [RB1]) and, when a complete restore snapshot is staged,
/// the `/restore` volume + `RHYPEDB_RESTORE_FROM(_FORCE)` so rhypedb restore-on-boots. rhypedb's
/// restore is idempotent + sentinel-guarded, so re-applying across a crash-respawn is safe;
/// [`ContainerSupervisor::finalize_restore`] clears the staging + resets this once healthy.
///
/// P4 data-plane authz (opt-in via `[database].rules`): when the host baked a `rules.rhype` +
/// the project's PUBLIC `jwks.json` into the meta volume, point the engine at them so it verifies
/// end-user JWTs offline and enforces default-deny rules. When neither is present the DB is
/// backend-only exactly as before — open on loopback by design (the tenant's own app is trusted),
/// `/admin/*` gated by the admin token, and the engine byte-for-byte unchanged. Setting
/// `RHYPEDB_RULES` WITHOUT a JWKS makes the engine refuse to start (fail-CLOSED): the correct
/// posture if the host couldn't provision keys — a rules-on DB must never serve open.
///
/// Always carries the offline embedding env ([`embedding_env`]).
fn db_manifest(admin_token: Option<&str>, meta_dir: &Path) -> ServerManifest {
    let mut env: HashMap<String, String> = embedding_env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if let Some(token) = admin_token {
        env.insert("RHYPEDB_ADMIN_TOKEN".to_string(), token.to_string());
    }
    // Probe the (persistent) meta volume, which `start_database` seeds/clears to reflect the
    // CURRENT deploy — so this is self-consistent across cold boot, restore, and finalize (which
    // all rebuild the manifest without re-seeding). Env values are the in-namespace MOUNT paths.
    let meta = meta_dir;
    if meta.join("rules.rhype").exists() {
        env.insert(
            "RHYPEDB_RULES".to_string(),
            "/etc/rhypedb/rules.rhype".to_string(),
        );
    }
    if meta.join("jwks.json").exists() {
        env.insert(
            "RHYPEDB_AUTH_JWKS".to_string(),
            "/etc/rhypedb/jwks.json".to_string(),
        );
    }
    let mut volumes = vec![
        VolumeMount {
            name: "rhypedb-data".into(),
            mount: "/data".into(),
        },
        VolumeMount {
            name: "rhypedb-meta".into(),
            mount: "/etc/rhypedb".into(),
        },
    ];
    if snapshot_is_complete(Path::new(RHYPEDB_RESTORE_STAGING)) {
        volumes.push(VolumeMount {
            name: "rhypedb-restore".into(),
            mount: "/restore".into(),
        });
        env.insert(
            "RHYPEDB_RESTORE_FROM".to_string(),
            "/restore/snapshot".to_string(),
        );
        env.insert("RHYPEDB_RESTORE_FROM_FORCE".to_string(), "1".to_string());
    }
    ServerManifest {
        port: 4200,
        cmd: vec![
            "/opt/rhypedb/bin/rhypedb-server".to_string(),
            "--data-dir".into(),
            "/data".into(),
            "--schema".into(),
            "/etc/rhypedb/schema.rhype".into(),
            "--listen".into(),
            "127.0.0.1:4200".into(),
            "--tcp-listen".into(),
            "127.0.0.1:4201".into(),
        ],
        env,
        working_dir: None,
        health_check: None,
        volumes,
    }
}

impl ContainerSupervisor {
    /// Start the managed database (RhypeDB) as a dedicated, loopback-only supervised
    /// server composed from the rhypedb runtime layer (`lowerdir=rhypedb:base`). This is
    /// NOT a tenant server: it never appears in `_servers/` or the route table, binds only
    /// 127.0.0.1:4200/4201, and is reachable solely by the project's own app over loopback.
    /// The schema (+ optional rules) are seeded into a meta volume bound at `/etc/rhypedb`;
    /// data lives on the persistent disk at `/data`. Runs through the same overlay+pivot,
    /// restart, health, and log machinery as every other layered server.
    pub async fn start_database(
        &self,
        admin_token: Option<&str>,
        schema: &[u8],
        rules: Option<&[u8]>,
        jwks: Option<&[u8]>,
        lowerdirs: Vec<PathBuf>,
    ) -> Result<()> {
        const NAME: &str = DB_SERVER_NAME;
        if lowerdirs.is_empty() {
            anyhow::bail!("managed DB has no layers");
        }
        // The DB MUST have a persistent disk (the host forces one when [database] is
        // declared); without /mnt/data its data would land on the ephemeral overlay
        // tmpfs and vanish on restart/hibernate — fail closed rather than lose data.
        if !Path::new("/mnt/data").exists() {
            anyhow::bail!(
                "no data disk mounted; refusing to start the managed DB on ephemeral storage"
            );
        }

        // Seed the schema (+ rules) into the meta volume BEFORE the bind — spawn binds
        // /mnt/data/volumes/rhypedb-meta → /etc/rhypedb, so the files must already exist.
        // Rewritten every boot from the current metadata image, so a redeploy's schema
        // takes effect on the next boot.
        let meta_src = PathBuf::from(RHYPEDB_META_DIR);
        std::fs::create_dir_all(&meta_src).context("create rhypedb meta volume dir")?;
        std::fs::write(meta_src.join("schema.rhype"), schema).context("seed DB schema")?;
        // Rules + JWKS (P4) reflect the CURRENT deploy: seed when present, and CLEAR a prior
        // deploy's copy when absent. The meta volume is persistent, so a stale `rules.rhype` +
        // `jwks.json` left behind would keep the engine enforcing an orphaned ruleset after the
        // tenant removed `[database].rules` — fail-safe only if we actively remove them.
        match rules {
            Some(r) => std::fs::write(meta_src.join("rules.rhype"), r).context("seed DB rules")?,
            None => {
                let _ = std::fs::remove_file(meta_src.join("rules.rhype"));
            }
        }
        match jwks {
            Some(j) => std::fs::write(meta_src.join("jwks.json"), j).context("seed DB JWKS")?,
            None => {
                let _ = std::fs::remove_file(meta_src.join("jwks.json"));
            }
        }
        let _ = std::fs::create_dir_all("/mnt/data/volumes/rhypedb-data");

        let manifest = db_manifest(admin_token, &meta_src);
        info!(
            port = manifest.port,
            layers = lowerdirs.len(),
            restore = manifest.env.contains_key("RHYPEDB_RESTORE_FROM"),
            "starting managed database (rhypedb, loopback-only)"
        );
        let process = spawn_server_layered(NAME, &manifest, &lowerdirs, &self.logs)?;
        let mut servers = self.servers.write().await;
        servers.push(ManagedServer {
            name: NAME.to_string(),
            manifest,
            rootfs_dir: PathBuf::from("/"),
            layers: Some(lowerdirs),
            process: Some(process),
            healthy: false,
            restart_count: 0,
            next_restart_at: None,
        });
        Ok(())
    }

    /// Respawn the managed DB so it restore-on-boots from the freshly-staged snapshot
    /// ([RB9]). The caller has already untarred a complete snapshot to [`RHYPEDB_RESTORE_STAGING`]
    /// (its `MANIFEST.json` present), so [`db_manifest`] now adds the `/restore` volume +
    /// `RHYPEDB_RESTORE_FROM`. Held under the servers write lock across kill→reap→respawn so
    /// the health loop can't race-respawn a plain (non-restoring) DB onto the same data dir,
    /// and rhypedb (single-writer) has released its data-dir lock before the restoring process
    /// starts.
    pub async fn restore_database(&self, admin_token: Option<&str>) -> Result<()> {
        let mut servers = self.servers.write().await;
        let srv = servers
            .iter_mut()
            .find(|s| s.name == DB_SERVER_NAME)
            .ok_or_else(|| anyhow::anyhow!("managed DB is not supervised"))?;
        let lowerdirs = srv
            .layers
            .clone()
            .ok_or_else(|| anyhow::anyhow!("managed DB has no layers"))?;
        if let Some(mut child) = srv.process.take() {
            let _ = child.start_kill();
            let _ = child.wait().await; // reap → release the single-writer data-dir lock
        }
        let manifest = db_manifest(admin_token, Path::new(RHYPEDB_META_DIR)); // sees the staged snapshot → restore env
        let process = spawn_server_layered(&srv.name, &manifest, &lowerdirs, &self.logs)?;
        srv.manifest = manifest;
        srv.process = Some(process);
        srv.healthy = false;
        srv.restart_count = 0;
        srv.next_restart_at = None;
        Ok(())
    }

    /// Called once a restore has completed (the DB is serving again): remove the staged
    /// snapshot and reset the DB's manifest to a normal (non-restoring) one, so a later
    /// health-loop respawn or cold boot doesn't re-point `RHYPEDB_RESTORE_FROM` at a
    /// now-deleted path. The running process is untouched (it already restored). Safe because
    /// "healthy" ⟹ rhypedb's own `RESTORE_DONE` sentinel is durable in the data dir, so the
    /// staging is no longer needed. Idempotent.
    pub async fn finalize_restore(&self, admin_token: Option<&str>) {
        let _ = std::fs::remove_dir_all(RHYPEDB_RESTORE_STAGING);
        let mut servers = self.servers.write().await;
        if let Some(srv) = servers.iter_mut().find(|s| s.name == DB_SERVER_NAME) {
            srv.manifest = db_manifest(admin_token, Path::new(RHYPEDB_META_DIR));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_manifest_p4_env_reflects_meta_volume() {
        // P4: db_manifest points the engine at the rules/JWKS ONLY when the host baked them into the
        // meta volume (the `[database].rules` opt-in), using the in-namespace MOUNT paths. Setting
        // RHYPEDB_RULES without a JWKS is deliberately allowed — the engine then fails CLOSED at
        // startup rather than serving an open DB.
        let base = std::env::temp_dir().join(format!("jkdb-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Neither present ⇒ rules-off: no P4 env at all (engine byte-unchanged), admin token rides.
        let m = db_manifest(Some("tok"), &base);
        assert_eq!(
            m.env.get("RHYPEDB_ADMIN_TOKEN").map(String::as_str),
            Some("tok")
        );
        assert!(!m.env.contains_key("RHYPEDB_RULES"));
        assert!(!m.env.contains_key("RHYPEDB_AUTH_JWKS"));

        // Both present ⇒ enforce: both env vars resolve to the bind-mount paths inside the DB ns.
        std::fs::write(base.join("rules.rhype"), b"match X {}").unwrap();
        std::fs::write(base.join("jwks.json"), br#"{"keys":[]}"#).unwrap();
        let m = db_manifest(None, &base);
        assert_eq!(
            m.env.get("RHYPEDB_RULES").map(String::as_str),
            Some("/etc/rhypedb/rules.rhype")
        );
        assert_eq!(
            m.env.get("RHYPEDB_AUTH_JWKS").map(String::as_str),
            Some("/etc/rhypedb/jwks.json")
        );
        assert!(!m.env.contains_key("RHYPEDB_ADMIN_TOKEN")); // None ⇒ unset

        // Rules present but JWKS missing (host couldn't provision keys) ⇒ RULES set, JWKS unset —
        // the fail-CLOSED posture: the engine refuses to start, never serves rules-off-by-accident.
        std::fs::remove_file(base.join("jwks.json")).unwrap();
        let m = db_manifest(None, &base);
        assert!(m.env.contains_key("RHYPEDB_RULES"));
        assert!(!m.env.contains_key("RHYPEDB_AUTH_JWKS"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn db_manifest_carries_offline_embedding_env_only() {
        let base = std::env::temp_dir().join(format!("jkdb-embed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let m = db_manifest(None, &base);
        for (k, v) in [
            ("ORT_DYLIB_PATH", "/opt/rhypedb/lib/libonnxruntime.so"),
            ("FASTEMBED_CACHE_DIR", "/opt/rhypedb/models"),
            ("HF_ENDPOINT", "http://127.0.0.1:0"),
        ] {
            assert_eq!(m.env.get(k).map(String::as_str), Some(v), "{k}");
        }
        // The app-facing connection vars are the APP's, never the engine's.
        assert!(!m.env.keys().any(|k| k.starts_with("JKBASE_")));
        let _ = std::fs::remove_dir_all(&base);
    }
}
