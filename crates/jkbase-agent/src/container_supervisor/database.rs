//! The managed database (RhypeDB) as a supervised, loopback-only server: its reserved name,
//! meta/restore volumes, manifest, and the start / restore / finalize lifecycle.

use super::start::{Spec, off_runtime};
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

/// The same for the next one's process to be there: mounts and an exec.
const STARTED_WITHIN: Duration = Duration::from_secs(120);

/// How often a restore looks whether the killed DB is gone, and the next one there.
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
    ///
    /// At boot, before the agent listens, as [`Self::start_all`].
    pub fn start_database(
        &self,
        admin_token: Option<&str>,
        schema: &[u8],
        rules: Option<&[u8]>,
        jwks: Option<&[u8]>,
        lowerdirs: Vec<PathBuf>,
    ) -> Result<()> {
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
        let spec = Spec {
            name: DB_SERVER_NAME.to_string(),
            manifest,
            rootfs_dir: PathBuf::from("/"),
            layers: Some(lowerdirs),
        };
        let process = (self.spawn)(&spec)?;
        self.supervise(spec, process);
        Ok(())
    }

    /// Respawn the managed DB so it restore-on-boots from the freshly-staged snapshot
    /// ([RB9]). The caller has already untarred a complete snapshot to [`RHYPEDB_RESTORE_STAGING`]
    /// (its `MANIFEST.json` present), so [`db_manifest`] now adds the `/restore` volume +
    /// `RHYPEDB_RESTORE_FROM`.
    pub async fn restore_database(&self, admin_token: Option<&str>) -> Result<()> {
        let token = admin_token.map(str::to_string);
        let manifest = off_runtime(move || {
            // sees the staged snapshot → restore env
            db_manifest(token.as_deref(), Path::new(RHYPEDB_META_DIR))
        })
        .await?;
        let kill = |old: &mut Child| {
            let _ = old.start_kill();
        };
        self.replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, kill)
            .await
    }

    /// `kill` the managed DB and, once it is gone, start it with `manifest`.
    ///
    /// - **Never two on the same data**: rhypedb is single-writer, so the next one starts only once
    ///   the old one is reaped, which is when its data-dir lock is released. An old one still being
    ///   started counts too: it is killed as soon as it is there ([`super::start`]).
    /// - **The `servers` lock is not held while it dies or starts.** Every routed request reads it,
    ///   and either takes as long as the disk does.
    /// - **The health loop may see it gone first**, and then starts the next one itself. So
    ///   `manifest` is in place before the kill: nothing starts the DB without it. If that start
    ///   fails, this begins one more, whose error is then the restore's.
    /// - **Not gone or not started within its time**: an error. The health loop starts it whenever
    ///   it is gone, and a start that was begun goes on.
    async fn replace_database(
        &self,
        manifest: ServerManifest,
        killed_within: Duration,
        started_within: Duration,
        kill: impl FnOnce(&mut Child),
    ) -> Result<()> {
        {
            let mut servers = self.servers();
            let srv = supervised(&mut servers)?;
            anyhow::ensure!(srv.layers.is_some(), "managed DB has no layers");
            srv.manifest = manifest;
            srv.restart_count = 0;
            srv.next_restart_at = None;
            srv.replacing = true;
            srv.healthy = false;
            if let Some(old) = &mut srv.process {
                kill(old);
            }
        }
        let gone_by = Instant::now() + killed_within;
        let mut started_by = None;
        let mut begun_here = false;
        loop {
            {
                let mut servers = self.servers();
                let srv = supervised(&mut servers)?;
                if srv.replacing && !srv.starting {
                    let gone = match &mut srv.process {
                        Some(old) => (old.try_wait())
                            .context("check whether the old database has stopped")?
                            .is_some(),
                        None => true,
                    };
                    if gone {
                        srv.process = None;
                        self.begin_start(srv);
                        begun_here = true;
                    }
                }
                // By this or by the health loop.
                if !srv.replacing {
                    if !srv.starting {
                        match srv.start_error.take() {
                            None => return Ok(()),
                            Some(e) if begun_here => return Err(e),
                            Some(_) => {
                                self.begin_start(srv);
                                begun_here = true;
                            }
                        }
                    }
                    started_by.get_or_insert_with(|| Instant::now() + started_within);
                }
            }
            let now = Instant::now();
            match started_by {
                Some(by) if now >= by => anyhow::bail!(
                    "the database process has not started yet; the database starts from the backup once it has"
                ),
                None if now >= gone_by => anyhow::bail!(
                    "the old database process has not stopped yet; the database starts from the backup once it has"
                ),
                _ => {}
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
        let token = admin_token.map(str::to_string);
        let manifest = off_runtime(move || {
            let _ = std::fs::remove_dir_all(RHYPEDB_RESTORE_STAGING);
            db_manifest(token.as_deref(), Path::new(RHYPEDB_META_DIR))
        });
        let Ok(manifest) = manifest.await else {
            return; // the agent is ending
        };
        if let Ok(srv) = supervised(&mut self.servers()) {
            srv.manifest = manifest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container_supervisor::test_support::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What shows that a DB was started for a restore.
    const RESTORING: u16 = 4299;

    /// A supervisor of a managed DB and one tenant server, the DB's pid, and the manifest to
    /// restore with.
    fn with_database() -> (ContainerSupervisor, i32, ServerManifest) {
        let containers = supervising(&[(DB_SERVER_NAME, 4200), ("web", 3000)]);
        let manifest = {
            let mut servers = containers.servers();
            let db = supervised(&mut servers).unwrap();
            db.layers = Some(vec![PathBuf::from("/layer")]);
            let mut manifest = db.manifest.clone();
            manifest.port = RESTORING;
            manifest
        };
        let pid = containers.pid(DB_SERVER_NAME).unwrap();
        (containers, pid, manifest)
    }

    /// Starts a DB only once `old` is gone and only to restore, and counts.
    fn counted(
        containers: ContainerSupervisor,
        old: i32,
    ) -> (ContainerSupervisor, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicUsize::new(0));
        let count = started.clone();
        let containers = containers.starting_by(move |spec| {
            count.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!exists(old), "started beside the old one");
            anyhow::ensure!(spec.manifest.port == RESTORING, "started as it was");
            Ok(alive_child())
        });
        (containers, started)
    }

    fn no_signal(_: &mut Child) {}

    #[tokio::test]
    async fn a_database_slow_to_die_holds_up_no_request_and_is_never_doubled() {
        let (containers, old, manifest) = with_database();
        let (containers, started) = counted(containers, old);
        // The signal is sent, and takes effect only when the test says so.
        let restore =
            containers.replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, no_signal);
        let meanwhile = async {
            for _ in 0..5 {
                tokio::time::sleep(KILLED_POLL).await;
                assert!(containers.get_server_for_route("web").is_some());
                containers.run_health_checks().await;
                assert!(exists(old) && started.load(Ordering::SeqCst) == 0);
            }
            kill_now(old);
        };
        let (restored, ()) = tokio::join!(restore, meanwhile);
        restored.unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 1);
        let mut servers = containers.servers();
        let db = supervised(&mut servers).unwrap();
        assert!(db.process.is_some() && !db.replacing);
    }

    #[tokio::test]
    async fn a_database_the_health_loop_started_first_is_left_alone() {
        let (containers, old, manifest) = with_database();
        let (containers, started) = counted(containers, old);
        let end = |_: &mut Child| kill_now(old);
        let restore = containers.replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, end);
        let health_loop = async {
            // Before the restore looks again.
            while started.load(Ordering::SeqCst) == 0 {
                containers.run_health_checks().await;
                tokio::task::yield_now().await;
            }
        };
        let (restored, ()) = tokio::join!(restore, health_loop);
        restored.unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_database_that_doesnt_die_is_given_up_on_but_not_replaced() {
        let (containers, old, manifest) = with_database();
        let (containers, started) = counted(containers, old);
        let gave_up = containers
            .replace_database(manifest, KILLED_POLL * 3, STARTED_WITHIN, no_signal)
            .await;
        assert!(gave_up.unwrap_err().to_string().contains("not stopped"));
        containers.run_health_checks().await;
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(containers.pid(DB_SERVER_NAME), Some(old));
        assert!(exists(old));
        // What the health loop starts once it is gone: never the database as it was, over
        // whose new writes the staged backup would go at some later start.
        let mut servers = containers.servers();
        assert_eq!(supervised(&mut servers).unwrap().manifest.port, RESTORING);
    }

    /// The old one was itself being started when the restore came. It is stopped once it is there,
    /// and the next one begins only then.
    #[tokio::test]
    async fn a_database_still_being_started_is_stopped_before_the_next_one() {
        let (containers, _, manifest) = with_database();
        let alive = Arc::new(std::sync::Mutex::new(Vec::<(i32, u16)>::new()));
        let (containers, disk) = Hanging::start_of(DB_SERVER_NAME, containers);
        let (hangs, started) = (containers.spawn.clone(), alive.clone());
        let containers = containers.starting_by(move |spec| {
            let mut started = started.lock().unwrap();
            assert!(!started.iter().any(|(pid, _)| exists(*pid)), "two at once");
            let child = hangs(spec)?;
            started.push((child.id().unwrap() as i32, spec.manifest.port));
            Ok(child)
        });
        containers.end(DB_SERVER_NAME);
        containers.run_health_checks().await;
        until("the start hangs", || disk.begun() == 1).await;

        let restore =
            containers.replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, no_signal);
        let meanwhile = async {
            for _ in 0..3 {
                tokio::time::sleep(KILLED_POLL * 2).await;
                containers.run_health_checks().await;
                assert_eq!(disk.begun(), 1);
            }
            disk.let_one_through();
            until("the next start", || disk.begun() == 2).await;
            disk.let_one_through();
        };
        let (restored, ()) = tokio::join!(restore, meanwhile);
        restored.unwrap();
        let started = alive.lock().unwrap();
        assert_eq!((started[0].1, started[1].1), (4200, RESTORING));
        assert!(!exists(started[0].0) && exists(started[1].0));
        assert_eq!(containers.pid(DB_SERVER_NAME), Some(started[1].0));
    }

    #[tokio::test]
    async fn a_start_that_hangs_is_given_up_on_and_still_ends_in_the_restore() {
        let (containers, old, manifest) = with_database();
        let (containers, disk) = Hanging::start_of(DB_SERVER_NAME, containers);
        let end = |_: &mut Child| kill_now(old);
        let gave_up = containers
            .replace_database(manifest, KILLED_WITHIN, KILLED_POLL * 3, end)
            .await;
        assert!(gave_up.unwrap_err().to_string().contains("not started"));
        containers.run_health_checks().await;
        disk.let_one_through();
        until("it is started", || containers.pid(DB_SERVER_NAME).is_some()).await;
        assert_eq!(disk.begun(), 1);
        let mut servers = containers.servers();
        assert_eq!(supervised(&mut servers).unwrap().manifest.port, RESTORING);
    }

    #[tokio::test]
    async fn a_start_of_the_health_loop_that_fails_is_tried_again_by_the_restore() {
        let (containers, old, manifest) = with_database();
        let (containers, started) = counted(containers, old);
        let starts = containers.spawn.clone();
        let count = started.clone();
        let containers = containers.starting_by(move |spec| {
            let started = starts(spec)?;
            anyhow::ensure!(count.load(Ordering::SeqCst) > 1, "not this time");
            Ok(started)
        });
        let restore =
            containers.replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, no_signal);
        let health_loop = async {
            // Without a pause in which the restore could look.
            containers.end(DB_SERVER_NAME);
            containers.run_health_checks().await;
        };
        let (restored, ()) = tokio::join!(restore, health_loop);
        restored.unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert!(containers.pid(DB_SERVER_NAME).is_some());
    }

    #[tokio::test]
    async fn a_start_that_fails_is_the_restores_error() {
        let (containers, old, manifest) = with_database();
        let containers = containers.starting_by(|_| anyhow::bail!("no such program"));
        let end = |_: &mut Child| kill_now(old);
        let failed = containers
            .replace_database(manifest, KILLED_WITHIN, STARTED_WITHIN, end)
            .await;
        assert_eq!(failed.unwrap_err().to_string(), "no such program");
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
