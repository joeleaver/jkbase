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
//! - **One at a time.** They share the staging directory, and the host may have given up on one that
//!   still runs here.

use crate::AgentState;
use crate::backends::{not_found_response, upgrade_permits};
use crate::container_supervisor::{
    ContainerSupervisor, RHYPEDB_DATA_DIR, RHYPEDB_RESTORE_DIR, snapshot_is_complete,
};
use crate::db_reach::{RHYPEDB_HTTP_PORT, db_secret_ok, too_many_db_connections};
use anyhow::{Context, Result};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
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

/// What a restore asks of the database's process.
trait Engine {
    /// Restart it, to restore the staged snapshot; back once it serves.
    async fn restart_on_snapshot(&self) -> Result<()>;
    /// It is done with the staged snapshot: delete that.
    async fn forget_snapshot(&self);
}

/// The real one.
struct Supervised {
    containers: Arc<ContainerSupervisor>,
    admin_token: Option<String>,
}

impl Engine for Supervised {
    async fn restart_on_snapshot(&self) -> Result<()> {
        let token = self.admin_token.as_deref();
        self.containers.restore_database(token).await?;
        if !wait_db_healthy(Duration::from_secs(300)).await {
            anyhow::bail!("managed DB did not become healthy after restore");
        }
        Ok(())
    }

    async fn forget_snapshot(&self) {
        let token = self.admin_token.as_deref();
        self.containers.finalize_restore(token).await;
    }
}

/// One restore, and where it works.
struct Restore<E> {
    staging: PathBuf,
    /// The engine's data directory.
    data: PathBuf,
    silence: Duration,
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
        let incoming = self.unpack(io).await?;
        self.stage(&incoming)?;
        self.engine.restart_on_snapshot().await?;
        let taken = self.data.join(TAKEN).exists();
        self.engine.forget_snapshot().await;
        anyhow::ensure!(taken, "the database started without taking the backup");
        Ok(())
    }

    /// Stream the tar off `io` to a temp file (bounded, never in RAM) and untar it into a fresh
    /// directory, which holds a complete snapshot.
    async fn unpack(&self, io: &mut (impl AsyncRead + Unpin)) -> Result<PathBuf> {
        let incoming = self.staging.join(".incoming");
        let tar_path = self.staging.join(".incoming.tar");
        std::fs::create_dir_all(&self.staging).context("create restore volume dir")?;
        let _ = std::fs::remove_dir_all(&incoming);
        let _ = std::fs::remove_file(&tar_path);
        if let Err(e) = self.receive(io, &tar_path).await {
            let _ = std::fs::remove_file(&tar_path);
            return Err(e);
        }

        // Untar traversal-safe (the `tar` crate refuses `..`/absolute escapes) on the blocking
        // pool. Then require a complete snapshot before publishing it.
        let incoming_c = incoming.clone();
        let tar_c = tar_path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            std::fs::create_dir_all(&incoming_c)?;
            let f = std::fs::File::open(&tar_c)?;
            let mut ar = tar::Archive::new(f);
            ar.set_preserve_permissions(false);
            ar.unpack(&incoming_c).context("untar restore snapshot")?;
            Ok(())
        })
        .await
        .context("untar task join")??;
        let _ = std::fs::remove_file(&tar_path);
        // Require a COMPLETE snapshot (MANIFEST.json + every listed SST + wal.log + schema.rhype),
        // not just a MANIFEST.json — a stream truncated at a tar-entry boundary after MANIFEST but
        // before an SST unpacks cleanly yet is unrestorable. Publishing it would brick the DB boot
        // (rhypedb fail-closes, and db_manifest would re-arm the restore every boot). Refuse
        // instead, so the DB simply boots its pre-restore data.
        if !snapshot_is_complete(&incoming) {
            let _ = std::fs::remove_dir_all(&incoming);
            anyhow::bail!("pushed archive is not a complete backup (truncated / missing files)");
        }
        Ok(incoming)
    }

    /// `io` to its end (the host half-closes after the archive), into `tar_path`.
    async fn receive(&self, io: &mut (impl AsyncRead + Unpin), tar_path: &Path) -> Result<()> {
        let mut f = tokio::fs::File::create(tar_path)
            .await
            .context("create restore tar")?;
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
        f.flush().await.context("flush restore tar")
    }

    /// Publish the complete snapshot `incoming` atomically: a partial one can never trigger a
    /// restore that would brick the DB boot. In this order: see the module's second rule.
    fn stage(&self, incoming: &Path) -> Result<()> {
        let snapshot = self.staging.join("snapshot");
        gone(std::fs::remove_dir_all(&snapshot)).context("clear the snapshot staged before")?;
        gone(std::fs::remove_file(self.data.join(TAKEN)))
            .context("clear the mark of the last restore")?;
        std::fs::rename(incoming, &snapshot).context("publish restore snapshot")
    }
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
mod tests {
    use super::*;

    /// Skips the snapshot its marker names, as rhypedb's `restore.rs` does; its data is `wal.log`.
    struct Fake {
        snapshot: PathBuf,
        data: PathBuf,
        /// It starts, but doesn't look at the snapshot.
        blind: bool,
    }

    impl Engine for Fake {
        async fn restart_on_snapshot(&self) -> Result<()> {
            let id = std::fs::read(self.snapshot.join("MANIFEST.json"))?;
            let marker = self.data.join(TAKEN);
            if !self.blind && std::fs::read(&marker).ok().as_ref() != Some(&id) {
                std::fs::copy(self.snapshot.join("wal.log"), self.data.join("wal.log"))?;
                std::fs::write(marker, id)?;
            }
            Ok(())
        }

        async fn forget_snapshot(&self) {
            std::fs::remove_dir_all(&self.snapshot).unwrap();
        }
    }

    fn restore(dir: &Path) -> Restore<Fake> {
        let (staging, data) = (dir.join("restore"), dir.join("data"));
        std::fs::create_dir_all(&data).unwrap();
        let engine = Fake {
            snapshot: staging.join("snapshot"),
            data: data.clone(),
            blind: false,
        };
        Restore {
            staging,
            data,
            silence: SILENCE,
            engine,
        }
    }

    /// A backup whose data is `name`.
    fn backup(name: &str) -> Vec<u8> {
        let mut ar = tar::Builder::new(Vec::new());
        let manifest = format!(r#"{{"created_at_ms":"{name}","ssts":[]}}"#);
        for (file, body) in [
            ("MANIFEST.json", manifest.as_str()),
            ("wal.log", name),
            ("schema.rhype", ""),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o600);
            h.set_cksum();
            ar.append_data(&mut h, file, body.as_bytes()).unwrap();
        }
        ar.into_inner().unwrap()
    }

    /// What `r` answers a host that sends `tar`.
    async fn push(r: &Restore<Fake>, running: &Mutex<()>, tar: &[u8]) -> String {
        let (mut host, mut guest) = tokio::io::duplex(1 << 20);
        host.write_all(tar).await.unwrap();
        host.shutdown().await.unwrap();
        r.serve(running, &mut guest).await;
        let mut answer = String::new();
        host.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn the_backup_restored_last_is_restored_again() {
        let dir = tempfile::tempdir().unwrap();
        let r = restore(dir.path());
        let one = Mutex::new(());
        let wal = r.data.join("wal.log");
        for name in ["a", "a", "b", "a", "a"] {
            std::fs::write(&wal, "bad writes").unwrap();
            assert_eq!(push(&r, &one, &backup(name)).await, "ok\n");
            assert_eq!(std::fs::read_to_string(&wal).unwrap(), name);
            assert!(!r.staging.join("snapshot").exists());
        }
        // A respawn after that keeps what is written since: the marker is back.
        assert!(r.data.join(TAKEN).exists());
    }

    #[tokio::test]
    async fn an_engine_that_did_not_take_it_is_no_ok() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = restore(dir.path());
        std::fs::write(r.data.join(TAKEN), "an older one").unwrap();
        r.engine.blind = true;
        assert_eq!(
            push(&r, &Mutex::new(()), &backup("a")).await,
            "err: the database started without taking the backup\n"
        );
        assert!(
            !r.staging.join("snapshot").exists(),
            "nor is it taken later"
        );
    }

    /// Else the next respawn would restore over live data, long after the owner was told it failed.
    #[tokio::test]
    async fn a_marker_that_stays_means_nothing_is_staged() {
        let dir = tempfile::tempdir().unwrap();
        let r = restore(dir.path());
        std::fs::create_dir(r.data.join(TAKEN)).unwrap();
        let answer = push(&r, &Mutex::new(()), &backup("a")).await;
        assert_eq!(answer, "err: clear the mark of the last restore\n");
        assert!(!r.staging.join("snapshot").exists());
    }

    /// Cut off before it is whole: the engine's marker stays too.
    #[tokio::test]
    async fn a_backup_cut_off_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let r = restore(dir.path());
        std::fs::write(r.data.join(TAKEN), "last").unwrap();
        // After the manifest: its header and one block.
        let answer = push(&r, &Mutex::new(()), &backup("a")[..1024]).await;
        assert!(answer.contains("not a complete backup"), "{answer}");
        assert!(!r.staging.join("snapshot").exists());
        assert!(r.data.join(TAKEN).exists());
    }

    #[tokio::test]
    async fn one_runs_at_a_time_and_a_silent_host_does_not_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = restore(dir.path());
        r.silence = Duration::from_millis(200);
        let one = Mutex::new(());
        let (mut host, mut guest) = tokio::io::duplex(1024);
        let silent = async {
            r.serve(&one, &mut guest).await;
            let mut answer = String::new();
            host.read_to_string(&mut answer).await.unwrap();
            answer
        };
        let second = async {
            let half = r.staging.join(".incoming.tar");
            while !half.exists() {
                tokio::task::yield_now().await;
            }
            let answer = push(&r, &one, &backup("a")).await;
            assert!(half.exists(), "the first one's is left alone");
            answer
        };
        let (first, second) = tokio::join!(silent, second);
        assert!(second.starts_with("err: an earlier restore is still running"));
        assert_eq!(first, "err: the backup stopped arriving\n");
        assert_eq!(push(&r, &one, &backup("a")).await, "ok\n");
    }

    #[test]
    fn a_full_disk_is_said_wherever_it_shows() {
        let io = |kind| std::io::Error::new(kind, "inner");
        let full = std::io::ErrorKind::StorageFull;
        let e = anyhow::Error::from(io(full)).context("write restore tar");
        assert_eq!(why_failed(&e), "write restore tar: the data disk is full");
        // Unpacking: the `tar` crate wraps what it met, and keeps its kind.
        struct Fails(std::io::ErrorKind);
        impl std::io::Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "inner"))
            }
        }
        let mut header = tar::Header::new_gnu();
        header.set_path("f").unwrap();
        header.set_size(1000);
        header.set_mode(0o600);
        header.set_cksum();
        let to = tempfile::tempdir().unwrap();
        let unpack = |kind| {
            let mut ar =
                tar::Archive::new(std::io::Read::chain(&header.as_bytes()[..], Fails(kind)));
            let e = ar.unpack(to.path()).unwrap_err();
            why_failed(&anyhow::Error::from(e).context("untar restore snapshot"))
        };
        assert_eq!(
            unpack(full),
            "untar restore snapshot: the data disk is full"
        );
        assert_eq!(
            unpack(std::io::ErrorKind::PermissionDenied),
            "untar restore snapshot"
        );
    }
}
