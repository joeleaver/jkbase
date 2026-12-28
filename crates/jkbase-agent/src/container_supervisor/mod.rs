//! The in-VM process supervisor for a project's server apps (and the managed DB): spawn,
//! reap, restart with backoff, health-probe, and route lookup. Spawning lives in [`spawn`],
//! the managed-database specifics in [`database`], the mail server's in [`mail`].

mod database;
pub(crate) mod log_pipe;
pub(crate) mod mail;
mod readiness;
mod spawn;
#[cfg(test)]
pub(crate) mod test_support;

use database::DB_SERVER_NAME;
pub(crate) use database::{RHYPEDB_DATA_DIR, RHYPEDB_RESTORE_DIR, snapshot_is_complete};
use mail::MAIL_SERVER_NAME;
pub(crate) use readiness::{Phase, Readiness};
use spawn::{bind_mount, extract_tarball, remount_rw, spawn_server_chroot, spawn_server_layered};

use crate::log_sink::LogSink;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Child;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMount {
    pub name: String,
    pub mount: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerManifest {
    pub port: u16,
    pub cmd: Vec<String>,
    pub env: HashMap<String, String>,
    pub working_dir: Option<String>,
    pub health_check: Option<HealthCheck>,
    #[serde(default)]
    pub volumes: Vec<VolumeMount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheck {
    pub path: String,
    pub interval_secs: u64,
    pub timeout_secs: u64,
}

struct ManagedServer {
    name: String,
    manifest: ServerManifest,
    /// Chroot root for legacy flat servers. Ignored when `layers` is set.
    rootfs_dir: PathBuf,
    /// erofs overlay stack (lowerdir mountpoints, app first) for layered servers.
    /// `None` ⇒ legacy flat chroot server.
    layers: Option<Vec<PathBuf>>,
    process: Option<Child>,
    /// `process` was killed to be replaced and may not be gone yet: until it is, nothing else is
    /// started, and it isn't probed. Whoever sees it gone starts the next one.
    replacing: bool,
    /// Whether the CURRENT `process` is accepting on `manifest.port` yet — the signal the request
    /// path waits on during a cold start instead of failing on the first refused connect. Replaced
    /// with each spawn ([`ManagedServer::set_process`]); see [`readiness`].
    readiness: Readiness,
    healthy: bool,
    /// Consecutive (re)spawn attempts since the server was last healthy. Reset to 0 once
    /// it passes a health check. Drives the exponential restart backoff so a crash-looping
    /// server doesn't hot-loop the supervisor (one respawn per health pass).
    restart_count: u32,
    /// Earliest instant the next (re)spawn may be attempted (the backoff gate). `None` ⇒
    /// respawn immediately on the next pass (a fresh server or a recovered one).
    next_restart_at: Option<Instant>,
}

impl ManagedServer {
    fn new(
        name: String,
        manifest: ServerManifest,
        rootfs_dir: PathBuf,
        layers: Option<Vec<PathBuf>>,
        process: Child,
    ) -> Self {
        let readiness = track(&name, &manifest, &process);
        Self {
            name,
            manifest,
            rootfs_dir,
            layers,
            process: Some(process),
            replacing: false,
            readiness,
            healthy: false,
            restart_count: 0,
            next_restart_at: None,
        }
    }

    /// Install a freshly spawned process (the previous one is already gone): it starts not
    /// ready, under a new readiness signal. Anyone still waiting on the old signal is released
    /// with `Exited` rather than left to sit out its window.
    fn set_process(&mut self, process: Child) {
        self.readiness.mark_exited();
        self.readiness = track(&self.name, &self.manifest, &process);
        self.process = Some(process);
        self.replacing = false;
        self.healthy = false;
    }
}

/// Start the readiness signal for `process`, just spawned to serve `manifest.port`.
fn track(name: &str, manifest: &ServerManifest, process: &Child) -> Readiness {
    Readiness::track(name, manifest.port, process.id(), readiness::STARTUP_WINDOW)
}

/// A routable server's port and the readiness signal of its current process.
pub(crate) struct RouteTarget {
    pub port: u16,
    pub readiness: Readiness,
}

pub struct ContainerSupervisor {
    servers: RwLock<Vec<ManagedServer>>,
    servers_dir: PathBuf,
    extract_dir: PathBuf,
    /// `server name` → its erofs overlay stack (lowerdir mountpoints, app first),
    /// resolved at boot from `_layers.json`. A server present here is layered
    /// (overlay + pivot_root); absent ⇒ legacy flat chroot.
    layer_map: HashMap<String, Vec<PathBuf>>,
    /// The process-wide shared log sink (owns the `seq` source + `boot_id`),
    /// constructed in `main` and handed to every log producer. See [`LogSink`].
    logs: Arc<LogSink>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub port: u16,
    pub running: bool,
    pub healthy: bool,
    /// Startup phase of the current process (`starting` / `ready` / `start_timed_out` /
    /// `exited`) — diagnostic, on `/_jkbase/health`.
    pub phase: Phase,
    /// The mail server alone, in a restore's hold ([`jkbase_common::mailbox::QUEUE_HELD_STATUS`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub queue_held: bool,
}

impl ContainerSupervisor {
    pub fn new(
        servers_dir: PathBuf,
        layer_map: HashMap<String, Vec<PathBuf>>,
        logs: Arc<LogSink>,
    ) -> Self {
        let extract_dir = PathBuf::from("/tmp/jkbase-servers");
        Self {
            servers: RwLock::new(Vec::new()),
            servers_dir,
            extract_dir,
            layer_map,
            logs,
        }
    }

    pub async fn start_all(&self) -> Result<()> {
        if !self.servers_dir.exists() {
            return Ok(());
        }

        let _ = std::fs::create_dir_all(&self.extract_dir);

        let mut entries: Vec<_> = Vec::new();
        for entry in std::fs::read_dir(&self.servers_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                entries.push((name, path));
            }
        }

        if entries.is_empty() {
            return Ok(());
        }

        let mut servers = self.servers.write().await;

        for (name, manifest_path) in entries {
            let manifest_content = std::fs::read_to_string(&manifest_path)
                .with_context(|| format!("failed to read manifest for server '{name}'"))?;
            let manifest: ServerManifest = serde_json::from_str(&manifest_content)
                .with_context(|| format!("failed to parse manifest for server '{name}'"))?;

            let layers = self.layer_map.get(&name).cloned();

            let (rootfs_dir, process) = if let Some(ref lowerdirs) = layers {
                // Layered server: the erofs overlay stack (app:runtime:base) provides
                // the root; the server runs in its own mount namespace and pivots into
                // the composed view. Volumes are bound inside that namespace by
                // spawn_server_layered. No rootfs tree lives in the metadata image.
                info!(server = %name, port = manifest.port, layers = lowerdirs.len(), "starting layered server (overlay+pivot_root)");
                let process = spawn_server_layered(&name, &manifest, lowerdirs, &self.logs)?;
                (PathBuf::from("/"), process)
            } else {
                // Legacy flat server: chroot into a self-contained rootfs tree.
                let pre_extracted = self.servers_dir.join(&name);
                let tarball = self.servers_dir.join(format!("{name}.tar.gz"));
                let has_volumes = !manifest.volumes.is_empty();

                let rootfs_dir = if pre_extracted.is_dir() && !has_volumes {
                    info!(server = %name, "using pre-extracted rootfs (read-only)");
                    pre_extracted
                } else if pre_extracted.is_dir() && has_volumes {
                    remount_rw("/srv/www");
                    info!(server = %name, "using pre-extracted rootfs (remounted rw for volume mounts)");
                    pre_extracted
                } else if tarball.exists() {
                    let extract_to = self.extract_dir.join(&name);
                    info!(server = %name, "extracting server rootfs to tmpfs");
                    extract_tarball(&tarball, &extract_to)?;
                    extract_to
                } else {
                    warn!(server = %name, "no rootfs found, skipping");
                    continue;
                };

                // Bind-mount persistent volumes into the container rootfs
                for vol in &manifest.volumes {
                    let src = PathBuf::from("/mnt/data/volumes").join(&vol.name);
                    let dst = rootfs_dir.join(vol.mount.trim_start_matches('/'));
                    if std::path::Path::new("/mnt/data").exists() {
                        let _ = std::fs::create_dir_all(&src);
                        let _ = std::fs::create_dir_all(&dst);
                        bind_mount(&src, &dst);
                        info!(server = %name, volume = %vol.name, mount = %vol.mount, "volume mounted");
                    } else {
                        warn!(server = %name, volume = %vol.name, "no data disk, skipping volume");
                    }
                }

                info!(server = %name, port = manifest.port, "starting server (chroot)");
                let process = spawn_server_chroot(&name, &manifest, &rootfs_dir, &self.logs)?;
                (rootfs_dir, process)
            };

            servers.push(ManagedServer::new(
                name, manifest, rootfs_dir, layers, process,
            ));
        }

        Ok(())
    }

    pub async fn status(&self) -> Vec<ServerStatus> {
        let servers = self.servers.read().await;
        servers
            .iter()
            .map(|s| {
                let running = s
                    .process
                    .as_ref()
                    .map(|p| p.id().is_some())
                    .unwrap_or(false);
                ServerStatus {
                    name: s.name.clone(),
                    port: s.manifest.port,
                    running,
                    healthy: s.healthy,
                    phase: s.readiness.phase(),
                    queue_held: s.name == mail::MAIL_SERVER_NAME
                        && crate::mailbox::holds_queue(&s.manifest),
                }
            })
            .collect()
    }

    pub async fn run_health_checks(&self) {
        let now = Instant::now();
        let mut servers = self.servers.write().await;
        for server in servers.iter_mut() {
            // Reap an exited process so the (re)spawn path below treats it like any other
            // server with no live process. Drop the handle (process = None) rather than
            // respawning inline — the backoff gate decides whether/when to respawn.
            if let Some(ref mut process) = server.process {
                match process.try_wait() {
                    Ok(Some(status)) => {
                        warn!(server = %server.name, exit_code = ?status.code(), "server process exited");
                        server.healthy = false;
                        server.process = None;
                        server.readiness.mark_exited();
                    }
                    Ok(None) if server.replacing => continue,
                    Ok(None) => {}
                    Err(e) => {
                        error!(server = %server.name, error = %e, "failed to check server status");
                        continue;
                    }
                }
            }

            // (Re)spawn any server with no live process — whether it just exited OR a prior
            // respawn itself errored (which previously left `process = None` and was NEVER
            // retried). Gated by an exponential backoff so a crash-looping server respawns
            // at most once per capped interval instead of once per health pass.
            if server.process.is_none() {
                if server.next_restart_at.is_some_and(|at| now < at) {
                    continue; // still backing off — retry on a later pass
                }
                let respawn = match &server.layers {
                    Some(lowerdirs) => {
                        spawn_server_layered(&server.name, &server.manifest, lowerdirs, &self.logs)
                    }
                    None => spawn_server_chroot(
                        &server.name,
                        &server.manifest,
                        &server.rootfs_dir,
                        &self.logs,
                    ),
                };
                server.restart_count = server.restart_count.saturating_add(1);
                server.next_restart_at = Some(now + restart_backoff(server.restart_count));
                match respawn {
                    Ok(new_process) => {
                        info!(server = %server.name, attempt = server.restart_count, "restarted server");
                        server.set_process(new_process);
                    }
                    Err(e) => {
                        error!(server = %server.name, attempt = server.restart_count, error = %e, "failed to restart server; retrying after backoff");
                    }
                }
                continue; // give the fresh (or still-absent) process a pass before probing
            }

            let check_path = server
                .manifest
                .health_check
                .as_ref()
                .map(|h| h.path.as_str())
                .unwrap_or("/");

            let addr = format!("127.0.0.1:{}", server.manifest.port);
            let was_healthy = server.healthy;
            server.healthy = tcp_health_check(&addr).await;

            if server.healthy && !was_healthy {
                info!(server = %server.name, port = server.manifest.port, path = %check_path, "server is healthy");
            } else if !server.healthy && was_healthy {
                warn!(server = %server.name, "server health check failed");
            }

            // A healthy server clears its restart backoff so a later crash restarts promptly, and
            // counts as ready (this is how a binder later than its startup window gets promoted).
            if server.healthy {
                server.readiness.mark_ready();
                server.restart_count = 0;
                server.next_restart_at = None;
            }
        }
    }

    /// True when the supervisor manages at least one process — tenant servers AND/OR the
    /// managed DB. (Counts the DB, which is not a `_servers/` entry, so a DB-only project
    /// still gets the health/respawn loop.) Call after `start_all` + `start_database`.
    pub async fn is_supervising(&self) -> bool {
        !self.servers.read().await.is_empty()
    }

    pub(crate) async fn get_server_for_route(&self, route_name: &str) -> Option<RouteTarget> {
        let servers = self.servers.read().await;
        servers
            .iter()
            // The managed DB is loopback-only and never routed: exclude it so a stray
            // route named `rhypedb` can never be proxied to (defense in depth — the host
            // also rejects such a route at deploy). See DB_SERVER_NAME. Nor is the mail server.
            .find(|s| {
                s.name == route_name
                    && ![DB_SERVER_NAME, MAIL_SERVER_NAME].contains(&s.name.as_str())
            })
            .map(|s| RouteTarget {
                port: s.manifest.port,
                readiness: s.readiness.clone(),
            })
    }
}

/// Exponential restart backoff: the wait before the next (re)spawn after `attempt`
/// consecutive attempts. The first respawn is immediate (the `next_restart_at` gate is
/// `None`); thereafter 1s, 2s, 4s, … doubling, capped at 60s. Bounds a crash-looping
/// server to one respawn per capped interval instead of one per health-check pass.
fn restart_backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(6); // 2^0..=2^6 → 1..=64s, then capped
    Duration::from_secs((1u64 << shift).min(60))
}

/// How long a health connect may take. Probes run under the `servers` write lock, which every
/// routed request reads, and a loopback connect to a server whose accept backlog is full isn't
/// refused — its SYN is dropped and retried for ~2 minutes. Unbounded, one wedged server stalled
/// all routing (and status) for that long each pass; a loopback connect that's answered at all
/// completes in microseconds.
const HEALTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

async fn tcp_health_check(addr: &str) -> bool {
    matches!(
        tokio::time::timeout(HEALTH_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_backoff_escalates_then_caps() {
        // First respawn is gated by next_restart_at=None (immediate); this is the wait
        // AFTER attempt N before attempt N+1: 1,2,4,8,16,32,64→capped 60, then steady 60.
        assert_eq!(restart_backoff(1), Duration::from_secs(1));
        assert_eq!(restart_backoff(2), Duration::from_secs(2));
        assert_eq!(restart_backoff(3), Duration::from_secs(4));
        assert_eq!(restart_backoff(4), Duration::from_secs(8));
        assert_eq!(restart_backoff(5), Duration::from_secs(16));
        assert_eq!(restart_backoff(6), Duration::from_secs(32));
        assert_eq!(restart_backoff(7), Duration::from_secs(60)); // 64 capped to 60
        assert_eq!(restart_backoff(100), Duration::from_secs(60));
        // Monotonic non-decreasing, never zero (the gate, not this fn, gives the immediate
        // first respawn) — so a crash loop can never hot-loop the supervisor.
        for n in 1..200u32 {
            assert!(restart_backoff(n) >= Duration::from_secs(1));
            assert!(restart_backoff(n + 1) >= restart_backoff(n));
        }
    }

    /// Every server is reachable by its own name wherever it stands in the list, the reserved
    /// ones never, and an unknown name reaches none.
    #[tokio::test]
    async fn each_server_is_routed_by_name_in_any_order() {
        const DB: (&str, u16) = (DB_SERVER_NAME, 4);
        const MAIL: (&str, u16) = (MAIL_SERVER_NAME, 5);
        let (web, api, jobs) = (("web", 1), ("api", 2), ("jobs", 3));
        for list in [
            &[web, api][..],
            &[api, web],
            &[web, api, jobs],
            &[jobs, web, api],
            &[api, jobs, web],
            &[DB, MAIL, web, api, jobs],
            &[jobs, DB, api, MAIL, web],
            &[web, api, jobs, MAIL, DB],
            &[DB, MAIL],
            &[],
        ] {
            let containers = test_support::supervising(list);
            for &(name, port) in list {
                let reserved = [DB, MAIL].contains(&(name, port));
                let routed = containers.get_server_for_route(name).await.map(|t| t.port);
                assert_eq!(routed, (!reserved).then_some(port), "{name} in {list:?}");
            }
            let unknown = containers.get_server_for_route("nope").await;
            assert!(unknown.is_none(), "{list:?}");
        }
    }
}
