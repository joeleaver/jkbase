//! [RB2]/[RB3]/[RB5] Managed-DB restore PUSH, the guest's side: `/_jkbase/db/restore`. The host
//! streams a backup tar; it is untarred IN-GUEST, a complete snapshot is staged atomically, and
//! rhypedb is respawned to restore from it at start.
//!
//! - **`ok` means the engine took this backup, now.** The engine skips the snapshot it restored
//!   last, which its [`TAKEN`] marker names: right for a respawn, wrong for an owner undoing what
//!   was written since. So the marker goes before a snapshot is staged, and has to be back once the
//!   engine serves.
//! - **The marker goes only while no snapshot is staged**: with one there, any respawn would restore
//!   it over live data.
//! - **A staged snapshot without the marker is swapped, never removed**: the engine deletes the marker
//!   first, so it may have been stopped halfway through its data, and only a whole snapshot, that one
//!   or the new one, mends it.
//! - **A snapshot is on the disk before anything makes way for it.** The engine deletes its data, then
//!   copies the snapshot, and starts over from that if the VM is killed in between. It doesn't sync
//!   what it reads: unsynced, the files could be there and empty.
//! - **Whole, or refused**: the host says how long the archive is ([`DB_RESTORE_BYTES_QUERY`]).
//! - **One at a time.** They share the staging directory, and the host may have given up on one that
//!   still runs here.
//! - **The disk is waited for off the runtime**, whose workers answer everything else meanwhile.

use crate::AgentState;
use crate::backends::{not_found_response, upgrade_permits};
use crate::container_supervisor::{
    ContainerSupervisor, RHYPEDB_DATA_DIR, RHYPEDB_RESTORE_DIR, off_runtime, snapshot_is_complete,
};
use crate::db_reach::{RHYPEDB_HTTP_PORT, db_secret_ok, too_many_db_connections};
use anyhow::{Context, Result};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use jkbase_common::DB_RESTORE_BYTES_QUERY;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;
use tracing::error;

/// Hard cap on a restore tar the host may push ([RB3]) — defense-in-depth so even a
/// host-authenticated push can't fill the data disk unbounded. The disk itself is the real
/// bound; this fails fast well before an accidental runaway.
const MAX_RESTORE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// How long the host may send nothing. A host that went without a word (this VM slept through it)
/// would else hold up every later restore.
const SILENCE: Duration = Duration::from_secs(10 * 60);

/// In the engine's data directory: the snapshot it restored last, written once that is durable.
const TAKEN: &str = "RESTORE_DONE";

/// How long the engine may take over a backup of `bytes`: to copy, sync and open it. 4 MiB/s is what
/// a busy hard disk leaves it. The largest backup's 73 minutes stay within the host's own deadline.
fn engine_deadline(bytes: u64) -> Duration {
    Duration::from_secs(300 + bytes / (4 << 20))
}

/// The one restore that may run.
static RUNNING: Mutex<()> = Mutex::const_new(());

/// The host Upgrades (splice-secret gated), pushes the tar, half-closes, and is told `ok` or
/// `err: …` in one line.
pub(crate) async fn handle_db_restore(
    state: Arc<AgentState>,
    mut req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    if !db_secret_ok(&state, &req) {
        return not_found_response();
    }
    if !Path::new("/mnt/data").exists() {
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(Full::new(Bytes::from("no data disk")))
            .unwrap();
    }
    if !jkbase_wsproxy::is_upgrade_request(req.headers()) {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::from("expected upgrade")))
            .unwrap();
    }
    let Ok(permit) = upgrade_permits().clone().try_acquire_owned() else {
        return too_many_db_connections();
    };
    let bytes = match announced_bytes(req.uri()) {
        Ok(bytes) => bytes,
        Err(e) => {
            error!(error = %format!("{e:#}"), "db restore refused");
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from("bad length")))
                .unwrap();
        }
    };
    let client_upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let _permit = permit;
        let mut io = match client_upgrade.await {
            Ok(upgraded) => TokioIo::new(upgraded),
            Err(e) => {
                error!(error = %e, "db restore: client upgrade failed");
                return;
            }
        };
        let restore = Restore {
            staging: PathBuf::from(RHYPEDB_RESTORE_DIR),
            data: PathBuf::from(RHYPEDB_DATA_DIR),
            silence: SILENCE,
            bytes,
            sync: on_disk(),
            engine: Supervised {
                containers: state.containers.clone(),
                admin_token: state.db_admin_token.clone(),
            },
        };
        restore.serve(&RUNNING, &mut io).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "jkbase-db-restore")
        .header(jkbase_common::DB_RESTORE_REPEATS_HEADER, "1")
        .body(Full::new(Bytes::new()))
        .unwrap()
}

/// How long the host says the archive is; `None` if it doesn't. One we can't read is not "doesn't":
/// a cut archive would pass for a whole one.
fn announced_bytes(uri: &hyper::Uri) -> Result<Option<u64>> {
    let mut said = (uri.query().unwrap_or_default().split('&'))
        .filter_map(|q| q.strip_prefix(DB_RESTORE_BYTES_QUERY));
    let Some(bytes) = said.next() else {
        return Ok(None);
    };
    anyhow::ensure!(said.next().is_none(), "two lengths");
    let bytes = bytes.parse().with_context(|| format!("length {bytes:?}"))?;
    Ok(Some(bytes))
}

/// What a restore asks of the database's process.
trait Engine {
    /// Restart it, to restore the staged snapshot; back once it serves, or not `within` that.
    async fn restart_on_snapshot(&self, within: Duration) -> Result<()>;
    /// It is done with the staged snapshot: delete that.
    async fn forget_snapshot(&self);
}

/// The real one.
struct Supervised {
    containers: Arc<ContainerSupervisor>,
    admin_token: Option<String>,
}

impl Engine for Supervised {
    async fn restart_on_snapshot(&self, within: Duration) -> Result<()> {
        let token = self.admin_token.as_deref();
        self.containers.restore_database(token).await?;
        if !wait_db_healthy(within).await {
            anyhow::bail!("managed DB did not become healthy after restore");
        }
        Ok(())
    }

    async fn forget_snapshot(&self) {
        let token = self.admin_token.as_deref();
        self.containers.finalize_restore(token).await;
    }
}

/// Puts one file or directory on the disk.
type SyncFn = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

fn on_disk() -> SyncFn {
    Arc::new(|path| std::fs::File::open(path)?.sync_all())
}

/// One restore, and where it works.
struct Restore<E> {
    staging: PathBuf,
    /// The engine's data directory.
    data: PathBuf,
    silence: Duration,
    /// How long the archive is, if the host said.
    bytes: Option<u64>,
    sync: SyncFn,
    engine: E,
}

impl<E: Engine> Restore<E> {
    /// Restore what `io` sends, unless another holds `running`, and answer how it went.
    async fn serve(&self, running: &Mutex<()>, io: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
        let result = match running.try_lock() {
            Ok(_one) => self.run(io).await,
            Err(_) => Err(anyhow::anyhow!(
                "an earlier restore is still running: try again in a few minutes"
            )),
        };
        let line = match &result {
            Ok(()) => "ok\n".to_string(),
            Err(e) => {
                error!(error = %format!("{e:#}"), "db restore failed");
                format!("err: {}\n", why_failed(e))
            }
        };
        let _ = io.write_all(line.as_bytes()).await;
        let _ = io.shutdown().await;
    }

    async fn run(&self, io: &mut (impl AsyncRead + Unpin)) -> Result<()> {
        let (incoming, bytes) = self.unpack(io).await?;
        self.stage(incoming).await?;
        let within = engine_deadline(bytes);
        self.engine.restart_on_snapshot(within).await?;
        let marker = self.data.join(TAKEN);
        let taken = off_runtime(move || marker.exists()).await?;
        self.engine.forget_snapshot().await;
        anyhow::ensure!(taken, "the database started without taking the backup");
        Ok(())
    }

    /// Stream the tar off `io` to a temp file (bounded, never in RAM) and untar it into a fresh
    /// directory, which holds a complete snapshot. That, and the tar's length.
    async fn unpack(&self, io: &mut (impl AsyncRead + Unpin)) -> Result<(PathBuf, u64)> {
        let incoming = self.staging.join(".incoming");
        let tar_path = self.staging.join(".incoming.tar");
        let (staging, old, old_tar) = (self.staging.clone(), incoming.clone(), tar_path.clone());
        let tar = off_runtime(move || {
            std::fs::create_dir_all(staging).context("create restore volume dir")?;
            let _ = std::fs::remove_dir_all(old);
            let _ = std::fs::remove_file(&old_tar);
            std::fs::File::create(old_tar).context("create restore tar")
        })
        .await??;
        let mut tar = tokio::fs::File::from_std(tar);
        let received = self.receive(io, &mut tar).await;
        let tar = tar.into_std().await;
        off_runtime(move || {
            drop(tar); // closing it may wait for the disk too
            let unpacked = received.and_then(|bytes| {
                untar(&tar_path, &incoming)?;
                Ok(bytes)
            });
            let _ = std::fs::remove_file(&tar_path);
            let bytes = unpacked?;
            // Require a COMPLETE snapshot (MANIFEST.json + every listed SST + wal.log + schema.rhype),
            // not just a MANIFEST.json — a stream truncated at a tar-entry boundary after MANIFEST but
            // before an SST unpacks cleanly yet is unrestorable. Publishing it would brick the DB boot
            // (rhypedb fail-closes, and db_manifest would re-arm the restore every boot). Refuse
            // instead, so the DB simply boots its pre-restore data.
            if !snapshot_is_complete(&incoming) {
                let _ = std::fs::remove_dir_all(&incoming);
                anyhow::bail!(
                    "pushed archive is not a complete backup (truncated / missing files)"
                );
            }
            Ok((incoming, bytes))
        })
        .await?
    }

    /// `io` to its end (the host half-closes after the archive), into `f`. Its length.
    async fn receive(
        &self,
        io: &mut (impl AsyncRead + Unpin),
        f: &mut tokio::fs::File,
    ) -> Result<u64> {
        let mut buf = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = tokio::time::timeout(self.silence, io.read(&mut buf))
                .await
                .context("the backup stopped arriving")?
                .context("read restore stream")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_RESTORE_BYTES {
                anyhow::bail!("restore stream exceeds {MAX_RESTORE_BYTES} bytes");
            }
            f.write_all(&buf[..n]).await.context("write restore tar")?;
        }
        f.flush().await.context("flush restore tar")?;
        if self.bytes.is_some_and(|all| all != total) {
            anyhow::bail!("the backup did not arrive whole");
        }
        Ok(total)
    }

    /// [`Place::stage`], off the runtime.
    async fn stage(&self, incoming: PathBuf) -> Result<()> {
        let place = Place {
            staging: self.staging.clone(),
            data: self.data.clone(),
            sync: self.sync.clone(),
        };
        off_runtime(move || place.stage(&incoming)).await?
    }
}

/// Untar traversal-safe (the `tar` crate refuses `..`/absolute escapes).
fn untar(tar_path: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    let mut ar = tar::Archive::new(std::fs::File::open(tar_path)?);
    ar.set_preserve_permissions(false);
    ar.unpack(to).context("untar restore snapshot")
}

/// Where a snapshot is staged. All of it waits for the disk.
struct Place {
    staging: PathBuf,
    data: PathBuf,
    sync: SyncFn,
}

impl Place {
    /// Publish the complete snapshot `incoming` atomically: a partial one can never trigger a
    /// restore that would brick the DB boot. In this order: see the module's second to fourth rule.
    fn stage(&self, incoming: &Path) -> Result<()> {
        const SYNC: &str = "write the backup to the disk";
        for path in tree(incoming).context(SYNC)? {
            (self.sync)(&path).context(SYNC)?;
        }
        let snapshot = self.staging.join("snapshot");
        if snapshot.exists() && !self.data.join(TAKEN).exists() {
            return self.swap(incoming, &snapshot).context(SYNC);
        }
        gone(std::fs::remove_dir_all(&snapshot)).context("clear the snapshot staged before")?;
        gone(std::fs::remove_file(self.data.join(TAKEN)))
            .context("clear the mark of the last restore")?;
        (self.sync)(&self.data).context(SYNC)?;
        std::fs::rename(incoming, &snapshot).context("publish restore snapshot")?;
        let published = (self.sync)(&self.staging);
        if published.is_err() {
            // Said to have failed: no later respawn may take it.
            let _ = std::fs::remove_dir_all(&snapshot);
        }
        published.context(SYNC)
    }

    /// Put the complete snapshot `incoming` in the place of the one staged: there is one at any time.
    fn swap(&self, incoming: &Path, snapshot: &Path) -> std::io::Result<()> {
        exchange(incoming, snapshot)?;
        let published = (self.sync)(&self.staging);
        if published.is_err() {
            // Said to have failed: what was staged before is again.
            exchange(incoming, snapshot)?;
        }
        // The other one, before the engine needs the room. If it stays, the next restore clears it.
        let _ = std::fs::remove_dir_all(incoming);
        published
    }
}

/// Swap what the names `a` and `b` stand for, in one step.
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
    let (a, b) = (name(a)?, name(b)?);
    // SAFETY: both names live, NUL-terminated, until it returns. By number: musl has no wrapper.
    let done = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    match done {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The files and directories of `dir`, itself last.
fn tree(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            paths.extend(tree(&entry.path())?);
        } else if kind.is_file() {
            paths.push(entry.path());
        }
    }
    paths.push(dir.to_path_buf());
    Ok(paths)
}

/// `removed`, where nothing to remove is fine.
fn gone(removed: std::io::Result<()>) -> std::io::Result<()> {
    match removed {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Why a restore failed, in the one line the host passes on to the project's owner: what was being
/// done, and whether the disk is full, which they can put right.
fn why_failed(e: &anyhow::Error) -> String {
    let full = e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == ErrorKind::StorageFull)
    });
    if full {
        format!("{e}: the data disk is full")
    } else {
        e.to_string()
    }
}

/// Poll the loopback DB `/health` until it serves 200 (⟹ rhypedb finished restore-on-boot and
/// opened the database) or the deadline passes.
async fn wait_db_healthy(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if db_health_probe().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

async fn db_health_probe() -> bool {
    let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", RHYPEDB_HTTP_PORT)).await else {
        return false;
    };
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        return false;
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri("/health")
        .header("host", "127.0.0.1")
        .body(Full::new(Bytes::new()))
        .unwrap();
    matches!(sender.send_request(req).await, Ok(r) if r.status() == StatusCode::OK)
}

#[cfg(test)]
mod tests;
