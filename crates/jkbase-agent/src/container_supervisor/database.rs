//! The managed database (RhypeDB) as a supervised, loopback-only server: its reserved name,
//! meta/restore volumes, manifest, and the start / restore / finalize lifecycle.

use super::spawn::spawn_server_layered;
use super::{ContainerSupervisor, ManagedServer, ServerManifest, VolumeMount};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Child;
use tracing::info;

/// Reserved supervised-server name of the managed database. It is loopback-only and must
/// NEVER be reachable via a tenant route: `get_server_for_route` excludes it, and the host
/// fences the name from `[routes.*]`/server/site names at deploy (validate_manifest).
pub(super) const DB_SERVER_NAME: &str = "rhypedb";

/// Agent-visible source of the DB's meta volume, bind-mounted to `/etc/rhypedb` inside the DB
/// server's namespace. `start_database` seeds the host-baked `schema.rhype` (+ optional
/// `rules.rhype` and the per-project `jwks.json`) here before the bind; `db_manifest` probes it
/// to decide whether to point the engine at the P4 rules/JWKS. Persistent (on the data disk), so
/// stale files from a prior deploy must be cleared, not merely overwritten.
const RHYPEDB_META_DIR: &str = "/mnt/data/volumes/rhypedb-meta";

/// The engine's `--data-dir`, as the agent sees it (the `rhypedb-data` volume).
pub(crate) const RHYPEDB_DATA_DIR: &str = "/mnt/data/volumes/rhypedb-data";

/// The restore volume, where [`crate::db_restore`] works.
pub(crate) const RHYPEDB_RESTORE_DIR: &str = "/mnt/data/volumes/rhypedb-restore";

/// Host-side path where a restore snapshot is staged (guest-written; the host never touches
/// it — [RB5]). Bound into the DB's namespace as `/restore` and pointed at by
/// `RHYPEDB_RESTORE_FROM=/restore/snapshot` when its `MANIFEST.json` is present. A complete
/// untar renames into place atomically, so a partial/interrupted restore is never visible.
const RHYPEDB_RESTORE_STAGING: &str = "/mnt/data/volumes/rhypedb-restore/snapshot";

/// How long a killed DB may take to be gone before a restore gives up on it. Normally milliseconds;
/// far longer means that its disk hangs.
const KILLED_WITHIN: Duration = Duration::from_secs(120);

/// How often a restore looks whether the killed DB is gone.
const KILLED_POLL: Duration = Duration::from_millis(20);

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
fn db_manifest(admin_token: Option<&str>, meta_dir: &Path) -> ServerManifest {
    let mut env = HashMap::new();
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

/// The managed DB among `servers`.
fn supervised(servers: &mut [ManagedServer]) -> Result<&mut ManagedServer> {
    (servers.iter_mut())
        .find(|s| s.name == DB_SERVER_NAME)
        .context("managed DB is not supervised")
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
        let _ = std::fs::create_dir_all(RHYPEDB_DATA_DIR);

        let manifest = db_manifest(admin_token, &meta_src);
        info!(
            port = manifest.port,
            layers = lowerdirs.len(),
            restore = manifest.env.contains_key("RHYPEDB_RESTORE_FROM"),
            "starting managed database (rhypedb, loopback-only)"
        );
        let process = spawn_server_layered(NAME, &manifest, &lowerdirs, &self.logs)?;
        let mut servers = self.servers.write().await;
        servers.push(ManagedServer::new(
            NAME.to_string(),
            manifest,
            PathBuf::from("/"),
            Some(lowerdirs),
            process,
        ));
        Ok(())
    }

    /// Respawn the managed DB so it restore-on-boots from the freshly-staged snapshot
    /// ([RB9]). The caller has already untarred a complete snapshot to [`RHYPEDB_RESTORE_STAGING`]
    /// (its `MANIFEST.json` present), so [`db_manifest`] now adds the `/restore` volume +
    /// `RHYPEDB_RESTORE_FROM`.
    pub async fn restore_database(&self, admin_token: Option<&str>) -> Result<()> {
        let manifest = db_manifest(admin_token, Path::new(RHYPEDB_META_DIR)); // sees the staged snapshot → restore env
        let kill = |old: &mut Child| {
            let _ = old.start_kill();
        };
        let spawn = |manifest: &ServerManifest, layers: &[PathBuf]| {
            spawn_server_layered(DB_SERVER_NAME, manifest, layers, &self.logs)
        };
        self.replace_database(manifest, KILLED_WITHIN, kill, spawn)
            .await
    }

    /// `kill` the managed DB and, once it is gone, `spawn` it with `manifest`.
    ///
    /// - **Never two on the same data**: rhypedb is single-writer, so the next one starts only once
    ///   the old one is reaped, which is when its data-dir lock is released.
    /// - **The `servers` lock is not held while it dies.** Every routed request reads it, and a
    ///   killed process stuck in disk I/O stays for as long as that takes.
    /// - **The health loop may see it gone first**, and then starts the next one itself. So
    ///   `manifest` is in place before the kill: nothing starts the DB without it.
    /// - **Not gone `within` that**: an error, and the health loop starts it whenever it is.
    async fn replace_database(
        &self,
        manifest: ServerManifest,
        within: Duration,
        kill: impl FnOnce(&mut Child),
        spawn: impl FnOnce(&ServerManifest, &[PathBuf]) -> Result<Child>,
    ) -> Result<()> {
        let layers = {
            let mut servers = self.servers.write().await;
            let srv = supervised(&mut servers)?;
            let layers = (srv.layers.clone()).context("managed DB has no layers")?;
            srv.manifest = manifest;
            srv.restart_count = 0;
            srv.next_restart_at = None;
            srv.replacing = true;
            srv.healthy = false;
            if let Some(old) = &mut srv.process {
                kill(old);
            }
            layers
        };
        let deadline = Instant::now() + within;
        loop {
            {
                let mut servers = self.servers.write().await;
                let srv = supervised(&mut servers)?;
                if !srv.replacing {
                    return Ok(()); // the health loop started it
                }
                let gone = match &mut srv.process {
                    Some(old) => (old.try_wait())
                        .context("check whether the old database has stopped")?
                        .is_some(),
                    None => true,
                };
                if gone {
                    srv.process = None;
                    let process = spawn(&srv.manifest, &layers)?;
                    srv.set_process(process);
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "the old database process has not stopped yet; the database starts from the backup once it has"
                );
            }
            tokio::time::sleep(KILLED_POLL).await;
        }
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
    use crate::container_supervisor::test_support::{alive_child, supervising};
    use std::cell::Cell;

    /// What shows that a DB was started for a restore.
    const RESTORING: u16 = 4299;

    /// A supervisor of a managed DB and one tenant server, the DB's pid, and the manifest to
    /// restore with.
    async fn with_database() -> (ContainerSupervisor, i32, ServerManifest) {
        let containers = supervising(&[(DB_SERVER_NAME, 4200), ("web", 3000)]);
        let (pid, manifest) = {
            let mut servers = containers.servers.write().await;
            let db = supervised(&mut servers).unwrap();
            db.layers = Some(vec![PathBuf::from("/layer")]);
            let pid = db.process.as_ref().unwrap().id().unwrap();
            let mut manifest = db.manifest.clone();
            manifest.port = RESTORING;
            (pid as i32, manifest)
        };
        (containers, pid, manifest)
    }

    /// Whether `pid` still exists, unreaped included.
    fn exists(pid: i32) -> bool {
        // SAFETY: signal 0 only checks.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn kill_now(pid: i32) {
        // SAFETY: a child of this test, not reaped yet.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }

    #[tokio::test]
    async fn a_database_slow_to_die_holds_up_no_request_and_is_never_doubled() {
        let (containers, old, manifest) = with_database().await;
        let started = Cell::new(false);
        let spawn = |manifest: &ServerManifest, _: &[PathBuf]| {
            assert!(!exists(old), "started beside the old one");
            assert_eq!(manifest.port, RESTORING);
            started.set(true);
            Ok(alive_child())
        };
        // The signal is sent, and takes effect only when the test says so.
        let restore = containers.replace_database(manifest, KILLED_WITHIN, |_| (), spawn);
        let meanwhile = async {
            for _ in 0..5 {
                tokio::time::sleep(KILLED_POLL).await;
                let routed = containers.get_server_for_route("web");
                let routed = tokio::time::timeout(Duration::from_secs(5), routed).await;
                assert!(routed.expect("routing waits for the database").is_some());
                containers.run_health_checks().await;
                assert!(exists(old) && !started.get());
            }
            kill_now(old);
        };
        let (restored, ()) = tokio::join!(restore, meanwhile);
        restored.unwrap();
        assert!(started.get());
        let mut servers = containers.servers.write().await;
        let db = supervised(&mut servers).unwrap();
        assert!(db.process.is_some() && !db.replacing);
    }

    #[tokio::test]
    async fn a_database_the_health_loop_started_first_is_left_alone() {
        let (containers, old, manifest) = with_database().await;
        let spawn = |_: &ServerManifest, _: &[PathBuf]| panic!("started a second one");
        let restore = containers.replace_database(manifest, KILLED_POLL * 10, |_| (), spawn);
        let health_loop = async {
            tokio::time::sleep(KILLED_POLL).await;
            let mut servers = containers.servers.write().await;
            let db = supervised(&mut servers).unwrap();
            kill_now(old);
            db.process.take().unwrap().wait().await.unwrap();
            db.set_process(alive_child());
        };
        let (restored, ()) = tokio::join!(restore, health_loop);
        restored.unwrap();
    }

    #[tokio::test]
    async fn a_database_that_doesnt_die_is_given_up_on_but_not_replaced() {
        let (containers, old, manifest) = with_database().await;
        let spawn = |_: &ServerManifest, _: &[PathBuf]| panic!("started beside the old one");
        let gave_up = containers
            .replace_database(manifest, KILLED_POLL * 3, |_| (), spawn)
            .await;
        assert!(gave_up.unwrap_err().to_string().contains("not stopped"));
        containers.run_health_checks().await;
        {
            let mut servers = containers.servers.write().await;
            let db = supervised(&mut servers).unwrap();
            assert_eq!(db.process.as_ref().and_then(Child::id), Some(old as u32));
            // What the health loop starts once it is gone: never the database as it was, over
            // whose new writes the staged backup would go at some later start.
            assert_eq!(db.manifest.port, RESTORING);
        }
        assert!(exists(old));
    }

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
}
