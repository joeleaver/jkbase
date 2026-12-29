//! The in-VM process supervisor for a project's server apps (and the managed DB): spawn,
//! reap, restart with backoff, health-probe, and route lookup. Spawning lives in [`spawn`], on a
//! thread of its own by [`start`]; the managed-database specifics in [`database`], the mail
//! server's in [`mail`].

mod database;
pub(crate) mod log_pipe;
pub(crate) mod mail;
mod readiness;
mod spawn;
mod start;
#[cfg(test)]
pub(crate) mod test_support;

use database::DB_SERVER_NAME;
pub(crate) use database::{RHYPEDB_DATA_DIR, RHYPEDB_RESTORE_DIR, snapshot_is_complete};
use mail::MAIL_SERVER_NAME;
use readiness::STARTUP_WINDOW;
pub(crate) use readiness::{Phase, Readiness};
use spawn::{bind_mount, extract_tarball, remount_rw};
pub(crate) use start::off_runtime;
use start::{Servers, Spawn, Spec, spawner};

use crate::log_sink::LogSink;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Child;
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
    /// How many processes it has had, so that what was learnt of one isn't taken for the next.
    generation: u64,
    /// A process is being started ([`start`]), and `process` is `None` until it is.
    starting: bool,
    /// Why the start begun last failed.
    start_error: Option<anyhow::Error>,
    /// `process`, or the one being started, is to be replaced and may not be gone yet: until it is,
    /// nothing else is started, and it isn't probed. Whoever sees it gone starts the next one.
    replacing: bool,
    /// Whether the CURRENT `process`, or the one being started, is accepting on `manifest.port`
    /// yet — the signal the request path waits on during a start instead of failing on the first
    /// refused connect. One for all its processes; see [`readiness`].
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
    fn new(spec: Spec, process: Child) -> Self {
        let Spec {
            name,
            manifest,
            rootfs_dir,
            layers,
        } = spec;
        let readiness = Readiness::track(&name, manifest.port, process.id(), STARTUP_WINDOW);
        Self {
            name,
            manifest,
            rootfs_dir,
            layers,
            process: Some(process),
            generation: 0,
            starting: false,
            start_error: None,
            replacing: false,
            readiness,
            healthy: false,
            restart_count: 0,
            next_restart_at: None,
        }
    }

    /// Install a freshly spawned process (the previous one is already gone): it starts not
    /// ready, with a startup window of its own, which those who waited for the start wait out too.
    fn set_process(&mut self, process: Child) {
        self.next_turn(process.id());
        self.process = Some(process);
        self.generation += 1;
        self.replacing = false;
        self.healthy = false;
    }

    /// A start was begun, or the process `pid` was just spawned.
    fn next_turn(&self, pid: Option<u32>) {
        let port = self.manifest.port;
        self.readiness.next(&self.name, port, pid, STARTUP_WINDOW);
    }

    /// Whether a connect to the port of the process it has now succeeded.
    fn probed(&mut self, healthy: bool) {
        let was_healthy = std::mem::replace(&mut self.healthy, healthy);
        if healthy && !was_healthy {
            let check = self.manifest.health_check.as_ref();
            let path = check.map_or("/", |h| h.path.as_str());
            info!(server = %self.name, port = self.manifest.port, path = %path, "server is healthy");
        } else if !healthy && was_healthy {
            warn!(server = %self.name, "server health check failed");
        }
        // A healthy server clears its restart backoff so a later crash restarts promptly, and
        // counts as ready (this is how a binder later than its startup window gets promoted).
        if healthy {
            self.readiness.mark_ready();
            self.restart_count = 0;
            self.next_restart_at = None;
        }
    }
}

/// A routable server's port and its readiness signal.
pub(crate) struct RouteTarget {
    pub port: u16,
    pub readiness: Readiness,
}

pub struct ContainerSupervisor {
    servers: Arc<Servers>,
    spawn: Arc<Spawn>,
    servers_dir: PathBuf,
    extract_dir: PathBuf,
    /// `server name` → its erofs overlay stack (lowerdir mountpoints, app first),
    /// resolved at boot from `_layers.json`. A server present here is layered
    /// (overlay + pivot_root); absent ⇒ legacy flat chroot.
    layer_map: HashMap<String, Vec<PathBuf>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub port: u16,
    pub running: bool,
    pub healthy: bool,
    /// Startup phase of the current process or the start under way (`starting` / `ready` /
    /// `start_timed_out` / `exited`) — diagnostic, on `/_jkbase/health`.
    pub phase: Phase,
    /// The mail server alone, in a restore's hold ([`jkbase_common::mailbox::QUEUE_HELD_STATUS`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub queue_held: bool,
}

impl ContainerSupervisor {
    /// `logs`: the process-wide shared sink, constructed in `main` and handed to every log
    /// producer. See [`LogSink`].
    pub fn new(
        servers_dir: PathBuf,
        layer_map: HashMap<String, Vec<PathBuf>>,
        logs: Arc<LogSink>,
    ) -> Self {
        let extract_dir = PathBuf::from("/tmp/jkbase-servers");
        Self {
            servers: Arc::default(),
            spawn: spawner(logs),
            servers_dir,
            extract_dir,
            layer_map,
        }
    }

    /// At boot, before the agent listens: nobody waits for it yet, so it starts them in place.
    pub fn start_all(&self) -> Result<()> {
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

        for (name, manifest_path) in entries {
            let manifest_content = std::fs::read_to_string(&manifest_path)
                .with_context(|| format!("failed to read manifest for server '{name}'"))?;
            let manifest: ServerManifest = serde_json::from_str(&manifest_content)
                .with_context(|| format!("failed to parse manifest for server '{name}'"))?;

            let layers = self.layer_map.get(&name).cloned();

            let rootfs_dir = if let Some(ref lowerdirs) = layers {
                // Layered server: the erofs overlay stack (app:runtime:base) provides
                // the root; the server runs in its own mount namespace and pivots into
                // the composed view. Volumes are bound inside that namespace by
                // spawn_server_layered. No rootfs tree lives in the metadata image.
                info!(server = %name, port = manifest.port, layers = lowerdirs.len(), "starting layered server (overlay+pivot_root)");
                PathBuf::from("/")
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
                rootfs_dir
            };

            let spec = Spec {
                name,
                manifest,
                rootfs_dir,
                layers,
            };
            let process = (self.spawn)(&spec)?;
            self.supervise(spec, process);
        }

        Ok(())
    }

    /// From here on `process` is restarted when it ends.
    fn supervise(&self, spec: Spec, process: Child) {
        self.servers().push(ManagedServer::new(spec, process));
    }

    /// From memory, whatever the disk or a server does.
    pub fn status(&self) -> Vec<ServerStatus> {
        self.servers()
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

    /// One pass: see who has ended, begin the starts that are due, and probe the others. Waits for
    /// no start, so one that hangs holds up neither the pass nor another server.
    pub async fn run_health_checks(&self) {
        let now = Instant::now();
        let mut to_probe = Vec::new();
        for server in self.servers().iter_mut() {
            if self.is_up(server, now) {
                to_probe.push((server.name.clone(), server.generation, server.manifest.port));
            }
        }
        for (name, generation, port) in to_probe {
            let healthy = tcp_health_check(&format!("127.0.0.1:{port}")).await;
            let mut servers = self.servers();
            // Of another process than the one probed, one that is gone or one about to go, it says
            // nothing: while the next is started, and if that fails, the generation is still the old.
            let probed = |s: &&mut ManagedServer| {
                let same = s.generation == generation && s.process.is_some();
                s.name == name && same && !s.replacing
            };
            if let Some(server) = servers.iter_mut().find(probed) {
                server.probed(healthy);
            }
        }
    }

    /// Whether `server` has a process to probe. If it has none and one is due, that is begun.
    fn is_up(&self, server: &mut ManagedServer, now: Instant) -> bool {
        // Reap an exited process so the (re)spawn path below treats it like any other
        // server with no live process. Drop the handle (process = None) rather than
        // respawning inline — the backoff gate decides whether/when to respawn.
        if let Some(ref mut process) = server.process {
            match process.try_wait() {
                Ok(Some(status)) => {
                    warn!(server = %server.name, exit_code = ?status.code(), "server process exited");
                    server.healthy = false;
                    server.process = None;
                }
                Ok(None) => return !server.replacing,
                Err(e) => {
                    error!(server = %server.name, error = %e, "failed to check server status");
                    return false;
                }
            }
        }

        // (Re)spawn any server with no live process — whether it just exited OR a prior
        // respawn itself errored. Gated by an exponential backoff so a crash-looping server
        // respawns at most once per capped interval instead of once per health pass.
        let backing_off = server.next_restart_at.is_some_and(|at| now < at);
        if !server.starting && !backing_off {
            server.restart_count = server.restart_count.saturating_add(1);
            server.next_restart_at = Some(now + restart_backoff(server.restart_count));
            self.begin_start(server);
        } else if !server.starting {
            // Only now: with a start due at once, those waiting go on to wait for that.
            server.readiness.mark_exited();
        }
        false // give the fresh (or still-absent) process a pass before probing
    }

    /// True when the supervisor manages at least one process — tenant servers AND/OR the
    /// managed DB. (Counts the DB, which is not a `_servers/` entry, so a DB-only project
    /// still gets the health/respawn loop.) Call after `start_all` + `start_database`.
    pub fn is_supervising(&self) -> bool {
        !self.servers().is_empty()
    }

    pub(crate) fn get_server_for_route(&self, route_name: &str) -> Option<RouteTarget> {
        self.servers()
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

/// How long a health connect may take. A loopback connect to a server whose accept backlog is full
/// isn't refused — its SYN is dropped and retried for ~2 minutes, which the pass would spend on
/// that one server; a loopback connect that's answered at all completes in microseconds.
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
                let routed = containers.get_server_for_route(name).map(|t| t.port);
                assert_eq!(routed, (!reserved).then_some(port), "{name} in {list:?}");
            }
            let unknown = containers.get_server_for_route("nope");
            assert!(unknown.is_none(), "{list:?}");
        }
    }
}
