//! Managed-DB executors ([RB*] + console DB tools): the host side of every operation the
//! control plane drives against a project's in-VM rhypedb — backup PULL into the platform store,
//! restore PUSH, the nightly backup loop, and the synchronous console ops (query / schema /
//! status / the owner's `rewrite-covers` pass). All of them reach the DB the same way: wake the
//! VM serving it, then talk to its agent's eth0 `/_jkbase/db/*` seam with the per-deploy splice
//! secret. The DB stays loopback-only and the admin token never leaves the guest.

use crate::db_backup_store;
use crate::db_retention::{nightly_due, to_prune};
use crate::log_shipper::LogShipper;
use crate::platform::PlatformState;
use crate::wake::wake_db_reach;
use anyhow::{Context, Result};
use jkbase_control::store::Store;
use jkbase_proxy::DomainMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Hard cap on a backup tar the agent may relay + the host stages ([RB3]). The tar is roughly
/// the DB's on-disk size (bounded by the RWO data disk); this ceiling fails a runaway/garbage
/// stream fast, well before it could exhaust host disk under the concurrency bound below.
pub(crate) const MAX_DB_BACKUP_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Nightly-loop cadence.
const DB_BACKUP_TICK: Duration = Duration::from_secs(30 * 60);
/// Max concurrent backup PULLS across the WHOLE host (on-demand AND nightly share this), so a
/// tenant spamming on-demand backups — or the nightly fan-out — can't stage many full-DB tars
/// into off-quota host disk at once (adversarial-review finding).
pub(crate) const DB_BACKUP_MAX_CONCURRENT: usize = 2;

/// Everything the backup/restore executors need. All handles are cheap Arc clones.
#[derive(Clone)]
pub(crate) struct DbBackupCtx {
    pub(crate) platform: Arc<Mutex<PlatformState>>,
    pub(crate) routing: jkbase_proxy::RoutingTable,
    pub(crate) domains: DomainMap,
    pub(crate) shipper: Arc<LogShipper>,
    pub(crate) store: Store,
    pub(crate) backups: Arc<db_backup_store::BackupStore>,
    /// Host-wide concurrency bound shared by on-demand + nightly backups.
    pub(crate) backup_sem: Arc<tokio::sync::Semaphore>,
    /// Per-project in-flight restore guard so two overlapping restores can't corrupt the shared
    /// staging dir (adversarial-review finding).
    pub(crate) restoring: Arc<std::sync::Mutex<HashSet<String>>>,
    /// The off-host backup job, if `--backup-config` is set: each completed backup is offered.
    pub(crate) offsite: Option<crate::offsite::Offsite>,
}

/// Client-side HTTP/1.1 `Upgrade` to `<vm_ip>:80{path}` presenting the reach-plane splice
/// secret (mirrors the proxy edge's `connect_agent`). On `101` returns the raw upgraded stream.
/// Used by the backup PULL and restore PUSH executors — the DB stays loopback-only, the agent
/// is the sole mediator. Keepalive-armed like every host→agent DB socket.
pub(crate) async fn connect_agent_db_upgrade(
    vm_ip: &str,
    path: &str,
    splice_secret: &str,
    proto: &str,
) -> Result<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>> {
    use http_body_util::Full;
    use hyper::body::Bytes;
    let stream = connect_agent_socket((vm_ip, 80u16)).await?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .context("agent handshake")?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let req = hyper::Request::builder()
        .method("GET")
        .uri(path)
        .header("host", vm_ip)
        .header("connection", "upgrade")
        .header("upgrade", proto)
        .header("x-jkbase-db-secret", splice_secret)
        .body(Full::<Bytes>::new(Bytes::new()))
        .context("agent req build")?;
    let mut resp = sender.send_request(req).await.context("agent send")?;
    if resp.status() != hyper::StatusCode::SWITCHING_PROTOCOLS {
        anyhow::bail!("agent refused {path} upgrade ({})", resp.status());
    }
    let upgraded = hyper::upgrade::on(&mut resp)
        .await
        .context("agent upgrade")?;
    Ok(hyper_util::rt::TokioIo::new(upgraded))
}

/// Pull a backup: wake the VM, relay the tar out of the agent, validate + store it, return
/// (size, manifest summary). The admin token never leaves the guest — the agent authorizes the
/// loopback `/admin/backup/stream` and relays only opaque tar bytes.
/// Take one backup: its size, manifest summary and SHA-256.
async fn do_db_backup(
    ctx: &DbBackupCtx,
    project_id: &str,
    backup_id: &str,
) -> Result<(u64, String, String)> {
    let secret = ctx
        .store
        .get_db_splice_secret(project_id)?
        .ok_or_else(|| anyhow::anyhow!("no reach-plane secret (managed DB not deployed?)"))?;
    let ip = wake_db_reach(
        project_id,
        ctx.platform.clone(),
        ctx.routing.clone(),
        ctx.domains.clone(),
        ctx.shipper.clone(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("wake project: {e:?}"))?;
    let mut upgraded =
        connect_agent_db_upgrade(&ip, "/_jkbase/db/backup", &secret, "jkbase-db-backup").await?;
    let staged = ctx
        .backups
        .stage(project_id, backup_id, &mut upgraded, MAX_DB_BACKUP_BYTES)
        .await?;
    let (size, sha256) = (staged.size_bytes, staged.sha256.clone());
    match ctx.backups.validate(&staged).await {
        Ok(summary) => {
            ctx.backups.commit(staged).await?;
            Ok((size, summary, sha256))
        }
        Err(e) => {
            ctx.backups.discard(staged).await;
            Err(e)
        }
    }
}

/// Max bytes the host buffers from the in-VM DB's HTTP response before relaying to the console.
/// The engine's query governor caps result ROWS; this bounds the host relay against a
/// pathological payload. Schema/status responses are tiny.
const MAX_DB_QUERY_RESP_BYTES: usize = 16 * 1024 * 1024;
/// Outer deadline on one console DB request (agent connect + engine round-trip). The engine
/// governor caps per-query wall-clock; this is the network-level backstop.
const DB_QUERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Send one PLAIN (non-upgrade) request to the agent's eth0 DB-proxy seam and read the bounded
/// JSON response. The DB stays loopback-only; the agent forwards only on its own hard-coded engine
/// paths (the open `/query|/schema|/status` plane, plus the single admin `rewrite-covers` route it
/// authorizes itself). Returns the agent's status + body.
///
/// The socket carries TCP keepalive ([`AGENT_KEEPALIVE`]): a VM that dies or is torn down without
/// a FIN/RST surfaces as an error within about a minute instead of pinning the caller (and, for a
/// long admin pass, its keep-warm hold and single-flight claim) until the outer deadline.
pub(crate) async fn agent_db_request(
    vm_ip: &str,
    path: &str,
    method: &str,
    splice_secret: &str,
    body: Vec<u8>,
) -> Result<jkbase_control::api::DbQueryResult> {
    use http_body_util::{BodyExt, Full, Limited};
    use hyper::body::Bytes;
    let stream = connect_agent_socket((vm_ip, 80u16)).await?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .context("agent handshake")?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", vm_ip)
        .header("content-type", "application/json")
        .header("x-jkbase-db-secret", splice_secret)
        .body(Full::<Bytes>::new(Bytes::from(body)))
        .context("agent req build")?;
    let resp = sender.send_request(req).await.context("agent send")?;
    let status = resp.status().as_u16();
    let collected = Limited::new(resp.into_body(), MAX_DB_QUERY_RESP_BYTES)
        .collect()
        .await
        .map_err(|_| {
            anyhow::anyhow!("db response too large (> {MAX_DB_QUERY_RESP_BYTES} bytes)")
        })?;
    Ok(jkbase_control::api::DbQueryResult {
        status,
        body: collected.to_bytes().to_vec(),
    })
}

/// Keepalive on the host→agent socket: first probe after 30s idle, then every 10s, dead after 3
/// misses. A live agent answers probes in-kernel even while the engine is busy for minutes, so
/// this never cuts a slow pass short — only a dead peer.
const AGENT_KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new()
    .with_time(Duration::from_secs(30))
    .with_interval(Duration::from_secs(10))
    .with_retries(3);

/// The ONE way the host opens a DB socket to an agent: connect, then arm [`AGENT_KEEPALIVE`], so no
/// host→agent DB path can forget it.
async fn connect_agent_socket(
    addr: impl tokio::net::ToSocketAddrs,
) -> Result<tokio::net::TcpStream> {
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .context("connect agent")?;
    socket2::SockRef::from(&stream)
        .set_tcp_keepalive(&AGENT_KEEPALIVE)
        .context("agent keepalive")?;
    Ok(stream)
}

/// Everything the synchronous console DB ops need (wired to `state.db_query_callback`). All
/// handles are cheap Arc clones.
#[derive(Clone)]
pub(crate) struct DbQueryCtx {
    pub(crate) platform: Arc<Mutex<PlatformState>>,
    pub(crate) routing: jkbase_proxy::RoutingTable,
    pub(crate) domains: DomainMap,
    pub(crate) shipper: Arc<LogShipper>,
    pub(crate) store: Store,
    /// The reach-plane live-relay registry. A `rewrite-covers` pass holds one slot in it for its
    /// whole lifetime: `conn_count > 0` keeps the DB VM out of idle hibernation (the default idle
    /// timeout is far shorter than a big store's pass), and a project delete / graceful drain
    /// (`cancel_project` / `cancel_all`) aborts the host side of the pass.
    pub(crate) relays: Arc<jkbase_proxy::db_relay::DbRelayRegistry>,
    /// Projects with a `rewrite-covers` pass in flight on this host (per-project single-flight).
    pub(crate) rewriting: Arc<std::sync::Mutex<HashSet<String>>>,
}

/// Proxy one console DB op to the project's managed DB (wired to `state.db_query_callback`):
/// resolve the reach-plane splice secret, wake the VM, and forward to the agent's eth0 seam.
/// `Err(String)` is a transport/wake failure; the engine's own errors ride back in the `Ok`
/// result's status (e.g. 400 for a parse/governor error).
pub(crate) async fn do_db_query(
    ctx: DbQueryCtx,
    project_id: String,
    op: jkbase_control::api::DbQueryOp,
) -> Result<jkbase_control::api::DbQueryResult, String> {
    use jkbase_control::api::DbQueryOp;
    let (path, method, body): (&str, &str, Vec<u8>) = match &op {
        DbQueryOp::Query(q) => (
            "/_jkbase/db/query",
            "POST",
            serde_json::to_vec(&serde_json::json!({ "query": q })).unwrap_or_default(),
        ),
        DbQueryOp::Schema => ("/_jkbase/db/schema", "GET", Vec::new()),
        DbQueryOp::Status => ("/_jkbase/db/status", "GET", Vec::new()),
        DbQueryOp::RewriteCovers => {
            return crate::db_admin::do_db_rewrite_covers(&ctx, &project_id).await;
        }
    };
    let secret = db_splice_secret(&ctx.store, &project_id)?;
    let ip = wake_db_reach(
        &project_id,
        ctx.platform,
        ctx.routing,
        ctx.domains,
        ctx.shipper,
    )
    .await
    .map_err(|e| format!("wake project: {e:?}"))?;
    tokio::time::timeout(
        DB_QUERY_DEADLINE,
        agent_db_request(&ip, path, method, &secret, body),
    )
    .await
    .map_err(|_| "database request timed out".to_string())?
    .map_err(|e| format!("{e:#}"))
}

pub(crate) fn db_splice_secret(store: &Store, project_id: &str) -> Result<String, String> {
    store
        .get_db_splice_secret(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no managed database deployed for this project".to_string())
}
/// Run one backup end-to-end (spawned by the on-demand callback + the nightly loop): acquire the
/// host-wide concurrency permit, execute, record the catalog outcome, and prune the catalog —
/// on EITHER outcome, so failed backups can never wedge the per-project row cap
/// (adversarial-review finding).
pub(crate) async fn run_db_backup(ctx: DbBackupCtx, project_id: String, backup_id: String) {
    // The project and database incarnations (and time) the data comes from, read before
    // anything is taken: an off-host copy is sealed for exactly these, or not sent (P0-KEY-2,
    // P0-CAT-2).
    let offsite_from = ctx.offsite.as_ref().map(|_| {
        let incarnation = ctx.store.db_incarnation(&project_id);
        (incarnation, crate::offsite::now_unix())
    });
    // Bound host-wide concurrent pulls (shared by on-demand + nightly). A closed semaphore never
    // happens (we never close it); on the impossible error, fail the backup rather than run
    // unbounded.
    let _permit = match ctx.backup_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            let _ = ctx.store.set_db_backup_status(
                &project_id,
                &backup_id,
                jkbase_control::store::BackupStatus::Failed,
                0,
                "",
            );
            return;
        }
    };
    match do_db_backup(&ctx, &project_id, &backup_id).await {
        Ok((size, summary, sha256)) => {
            let _ = ctx.store.set_db_backup_status(
                &project_id,
                &backup_id,
                jkbase_control::store::BackupStatus::Complete,
                size,
                &summary,
            );
            info!(project = %project_id, backup = %backup_id, size, "managed-db backup complete");
            if let (Some(offsite), Some((incarnation, taken_unix))) = (&ctx.offsite, offsite_from) {
                offer_offsite_copy(
                    &ctx,
                    offsite,
                    &project_id,
                    &backup_id,
                    sha256,
                    incarnation,
                    taken_unix,
                );
            }
        }
        Err(e) => {
            warn!(project = %project_id, backup = %backup_id, error = %e, "managed-db backup failed");
            let _ = ctx.store.set_db_backup_status(
                &project_id,
                &backup_id,
                jkbase_control::store::BackupStatus::Failed,
                0,
                "",
            );
            let _ = ctx.backups.delete(&project_id, &backup_id).await;
        }
    }
    // Prune on EVERY outcome so a run of failures can't fill the per-project row cap and
    // permanently disable backups for the project.
    prune_db_backups(&ctx, &project_id).await;
}

/// Offer a completed backup to the off-host job. Managed databases are always copied, whatever
/// the project's opt-in (that gates data disks only). Anything missing is logged and skipped.
fn offer_offsite_copy(
    ctx: &DbBackupCtx,
    offsite: &crate::offsite::Offsite,
    project_id: &str,
    backup_id: &str,
    tar_sha256: String,
    incarnation: anyhow::Result<Option<jkbase_control::store::DbIncarnation>>,
    taken_unix: u64,
) {
    let incarnation = match incarnation {
        Ok(Some(i)) => i,
        // Deleted, or its database dropped, before the backup began: nothing goes off-host.
        // Warn: a drop whose reap then failed leaves a live DB here, uncopied until the drop
        // is retried or the project redeploys.
        Ok(None) => {
            warn!(project = %project_id, "off-host copy skipped: no managed-DB incarnation on record");
            return;
        }
        Err(e) => {
            warn!(project = %project_id, error = %e, "off-host copy skipped: no incarnation");
            return;
        }
    };
    let tar = match ctx.backups.committed_path(project_id, backup_id) {
        Ok(p) => p,
        Err(e) => {
            warn!(project = %project_id, error = %e, "off-host copy skipped: no tar path");
            return;
        }
    };
    offsite.offer_db_copy(crate::offsite::DbCopy {
        project_id: project_id.to_string(),
        generation: incarnation.project_generation,
        db_incarnation: incarnation.incarnation,
        tar,
        tar_sha256,
        taken_unix,
    });
}

/// Push a restore: resolve the (Complete) backup, wake the VM, and stream the tar to the agent,
/// which untars it in-guest and respawns rhypedb. Reads back the agent's `ok`/`err:` line.
async fn do_db_restore(ctx: &DbBackupCtx, project_id: &str, backup_id: &str) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Serialize restores per project: two overlapping restores share the same in-guest staging
    // paths and would corrupt each other (adversarial-review finding). RAII-remove on return.
    struct RestoreGuard(Arc<std::sync::Mutex<HashSet<String>>>, String);
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            self.0.lock().unwrap().remove(&self.1);
        }
    }
    {
        let mut set = ctx.restoring.lock().unwrap();
        if !set.insert(project_id.to_string()) {
            anyhow::bail!("a restore is already in progress for this project");
        }
    }
    let _guard = RestoreGuard(ctx.restoring.clone(), project_id.to_string());

    let backup = ctx
        .store
        .get_db_backup(project_id, backup_id)?
        .ok_or_else(|| anyhow::anyhow!("backup not found"))?;
    if backup.status != jkbase_control::store::BackupStatus::Complete {
        anyhow::bail!(
            "backup {backup_id} is not restorable (status {:?})",
            backup.status
        );
    }
    let secret = ctx
        .store
        .get_db_splice_secret(project_id)?
        .ok_or_else(|| anyhow::anyhow!("no reach-plane secret"))?;
    let ip = wake_db_reach(
        project_id,
        ctx.platform.clone(),
        ctx.routing.clone(),
        ctx.domains.clone(),
        ctx.shipper.clone(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("wake project: {e:?}"))?;
    let mut tar = ctx.backups.open_read(project_id, backup_id).await?;
    let mut upgraded =
        connect_agent_db_upgrade(&ip, "/_jkbase/db/restore", &secret, "jkbase-db-restore").await?;
    tokio::io::copy(&mut tar, &mut upgraded)
        .await
        .context("stream backup to agent")?;
    // Half-close the write half → the agent sees a clean EOF for the tar, processes it, then
    // writes its status line back on the still-open read half.
    upgraded
        .shutdown()
        .await
        .context("half-close restore push")?;
    let mut status = String::new();
    upgraded
        .read_to_string(&mut status)
        .await
        .context("read restore status")?;
    let status = status.trim();
    if status == "ok" {
        Ok(())
    } else {
        anyhow::bail!(
            "agent restore: {}",
            if status.is_empty() {
                "no response"
            } else {
                status
            }
        )
    }
}

pub(crate) async fn run_db_restore(ctx: DbBackupCtx, project_id: String, backup_id: String) {
    let done = do_db_restore(&ctx, &project_id, &backup_id).await;
    end_db_restore(&ctx.store, &project_id, &backup_id, done);
}

/// Log how a restore ended, which is all that says so, and record one that went well.
fn end_db_restore(store: &Store, project_id: &str, backup_id: &str, done: Result<()>) {
    match done {
        Ok(()) => {
            info!(project = %project_id, backup = %backup_id, "managed-db restore complete");
            if let Err(e) = store.record_db_restored(project_id, backup_id) {
                warn!(project = %project_id, backup = %backup_id, error = %e, "restore not recorded: a backup placed by restore-db stays until it is restored again");
            }
        }
        Err(e) => {
            warn!(project = %project_id, backup = %backup_id, error = %e, "managed-db restore failed")
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Bound the per-project catalog ([`to_prune`]), deleting rows along with their blobs. Run after
/// every attempt, so a run of failures can't wedge the row cap and disable backups.
async fn prune_db_backups(ctx: &DbBackupCtx, project_id: &str) {
    let Ok(backups) = ctx.store.list_db_backups(project_id) else {
        return;
    };
    for b in to_prune(backups, now_ms()) {
        let _ = ctx.backups.delete(project_id, &b.backup_id).await;
        let _ = ctx.store.delete_db_backup(project_id, &b.backup_id);
    }
}

/// Nightly automatic backups ([RB12]): each tick, back up every managed-DB project whose newest
/// TERMINAL (Complete or Failed) backup is a day old (or has none, [`nightly_due`]), skipping any
/// project with a backup already in flight. Concurrency is bounded inside
/// `run_db_backup` by the host-wide `backup_sem` (shared with on-demand). Considering Failed too
/// gives a failing project a full interval of backoff instead of re-firing every 30-min tick.
/// Single-host owns all projects today (mirrors `scheduler_loop`); a future HA layer gates on
/// ownership.
pub(crate) async fn db_backup_nightly_loop(ctx: DbBackupCtx) {
    loop {
        tokio::time::sleep(DB_BACKUP_TICK).await;
        let now_ms = now_ms();
        let projects = match ctx.store.list_projects() {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "nightly db-backup: could not list projects");
                continue;
            }
        };
        for proj in projects {
            let pid = proj.id.clone();
            // A managed DB that has been deployed has a minted admin token.
            if !matches!(ctx.store.get_db_admin_token(&pid), Ok(Some(_))) {
                continue;
            }
            // Skip if a backup is already in flight (single-flight, shared with on-demand).
            if matches!(ctx.store.has_active_backup(&pid), Ok(true)) {
                continue;
            }
            let due = ctx
                .store
                .list_db_backups(&pid)
                .is_ok_and(|all| nightly_due(&all, now_ms));
            if !due {
                continue;
            }
            let tenant_id = proj.tenant_id.clone().unwrap_or_default();
            let row = match ctx.store.create_db_backup_auto(&pid, &tenant_id) {
                Ok(r) => r,
                Err(e) => {
                    warn!(project = %pid, error = %e, "nightly db-backup: could not record row");
                    continue;
                }
            };
            // run_db_backup acquires the shared concurrency permit itself; spawn and move on.
            tokio::spawn(run_db_backup(ctx.clone(), pid, row.backup_id.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::{PlacedBackup, Project, ProjectState};

    /// Else it would be kept for ever.
    #[test]
    fn a_placed_backup_waits_no_more_once_restored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        let project = Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        };
        store.create_project(&project).unwrap();
        let generation = store.project_generation("p").unwrap().unwrap();
        store
            .place_db_backup(PlacedBackup {
                project_id: "p",
                generation: &generation,
                backup_id: "b",
                record: "r",
                taken_unix: 1,
                size_bytes: 1,
                summary: "",
            })
            .unwrap();
        let waits = || store.get_db_backup("p", "b").unwrap().unwrap().is_waiting();
        end_db_restore(&store, "p", "b", Err(anyhow::anyhow!("failed")));
        assert!(waits());
        end_db_restore(&store, "p", "b", Ok(()));
        assert!(!waits());
    }

    /// A socket from the shared connect helper (what both host→agent DB paths use) carries the
    /// keepalive with the intended timing.
    #[tokio::test]
    async fn agent_sockets_carry_keepalive() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = connect_agent_socket(l.local_addr().unwrap()).await.unwrap();
        let r = socket2::SockRef::from(&s);
        assert!(r.keepalive().unwrap());
        assert_eq!(r.tcp_keepalive_time().unwrap(), Duration::from_secs(30));
        assert_eq!(r.tcp_keepalive_interval().unwrap(), Duration::from_secs(10));
        assert_eq!(r.tcp_keepalive_retries().unwrap(), 3);
    }
}
