//! Managed-DB restore ([RB2]/[RB5]): push a stored backup to the agent of the VM serving the
//! database, and put on record how it ended, which is what the project's owner is told.
//!
//! - **The owner's words and the operator's are two.** What failed here is said to the owner in
//!   fixed text; the cause, which names addresses and paths of this machine, goes to the log.
//! - **The agent's answer is a tenant's to write**: it is read to a bound, made printable, cut to
//!   length, and said to be the guest's.
//! - **"Done" means that the backup was restored.** An agent from before that promise lets the
//!   engine skip the backup it restored last, and answers `ok`. What this server has on record can't
//!   tell when: only the guest knows what its engine took, also from servers before this one. So
//!   with such an agent every restore ends as [`Restored::MaybeSkipped`].
//! - **The VM stays awake for all of it** ([`held_awake`]): one asleep would let the restore fail here,
//!   and finish it at the next wake.
//! - **Every restore ends**: one that hangs at a deadline, one that panics, and one the server's
//!   own end cut off at the next boot ([`CUT_OFF`]). A row left running would refuse all later ones.

use crate::db_admin::{hold_db_vm_warm, hold_refused, owner_charge};
use crate::db_ops::{DbBackupCtx, connect_agent_socket, upgrade_agent};
use crate::wake::wake_db_reach;
use anyhow::{Context, Error};
use jkbase_control::store::{BackupStatus, DbRestore, Restored, Store};
use jkbase_proxy::{DbReach, WakeError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{info, warn};

/// Far above what a full-size backup takes. `jkbase db restore` waits a little longer than this.
const DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);
/// How much of the agent's answer is read, and how much of that the owner is shown.
const ANSWER_BYTES: u64 = 4096;
const ANSWER_SHOWN: usize = 200;

/// Why a restore failed that was running when the server went.
pub(crate) const CUT_OFF: &str = "the server restarted before the restore ended";

const UNREADABLE: &str = "the server could not read the backup's file";
const SERVER: &str = "the server could not read its records";

/// A failed restore.
#[derive(Debug)]
struct Failed {
    /// For the owner. Nothing of this machine's own in it.
    told: String,
    /// For the log.
    cause: Error,
}

fn failed(told: impl Into<String>, cause: impl Into<Error>) -> Failed {
    Failed {
        told: told.into(),
        cause: cause.into(),
    }
}

/// `result`, or `told` to the owner and its error to the log.
fn or_tell<T>(result: anyhow::Result<T>, told: &str) -> Result<T, Failed> {
    result.map_err(|e| failed(told, e))
}

/// Drive the restore just begun, `row`, to its end on record.
pub(crate) async fn run_db_restore(ctx: DbBackupCtx, project_id: String, row: DbRestore) {
    let store = ctx.store.clone();
    let (project, backup) = (project_id.clone(), row.backup_id.clone());
    let done = to_an_end(DEADLINE, async move {
        held_awake(&ctx, &project, drive(&ctx, &project, &backup)).await
    })
    .await;
    end(&store, &project_id, &row, done);
}

/// Run `restore` until it ends, by itself or not.
async fn to_an_end(
    deadline: Duration,
    restore: impl Future<Output = Result<Restored, Failed>> + Send + 'static,
) -> Result<Restored, Failed> {
    // A task of its own, whose panic is a result here.
    match tokio::spawn(tokio::time::timeout(deadline, restore)).await {
        Ok(Ok(done)) => done,
        Ok(Err(late)) => Err(failed("it took too long, and was given up", late)),
        Err(panic) => Err(failed("the server failed while restoring", panic)),
    }
}

/// Run `restore` with the VM of `project_id`'s database held awake, from before it is woken. On the
/// owner's quota, as any connection: how long it takes is up to the guest. Released however it ends.
async fn held_awake<T>(
    ctx: &DbBackupCtx,
    project_id: &str,
    restore: impl Future<Output = Result<T, Failed>>,
) -> Result<T, Failed> {
    let charge = or_tell(
        owner_charge(&ctx.store, project_id).map_err(Error::msg),
        SERVER,
    )?;
    let (_hold, cancel) = hold_db_vm_warm(&ctx.relays, project_id, charge.as_ref())
        .map_err(|r| failed(hold_refused(r), anyhow::anyhow!("no keep-warm hold: {r:?}")))?;
    tokio::select! {
        biased;
        done = restore => done,
        _ = cancel.cancelled() => Err(failed(
            "it was stopped: the server is restarting, or the project was deleted",
            Error::msg("keep-warm hold cancelled"),
        )),
    }
}

/// Resolve the backup, wake the VM, and push the tar to the agent, which untars it in-guest and
/// respawns rhypedb.
async fn drive(ctx: &DbBackupCtx, project_id: &str, backup_id: &str) -> Result<Restored, Failed> {
    let backup = or_tell(ctx.store.get_db_backup(project_id, backup_id), SERVER)?;
    if backup.is_none_or(|b| b.status != BackupStatus::Complete) {
        let gone = Error::msg("no longer a complete backup");
        return Err(failed("the backup is no longer there", gone));
    }
    let deployed = or_tell(ctx.store.get_db_splice_secret(project_id), SERVER)?;
    or_tell(
        deployed.context("no reach-plane secret"),
        "the project has no database deployed: deploy it, then restore again",
    )?;
    let db = wake_db_reach(
        project_id,
        ctx.platform.clone(),
        ctx.routing.clone(),
        ctx.domains.clone(),
        ctx.shipper.clone(),
    )
    .await
    .map_err(not_awake)?;
    let tar = or_tell(
        ctx.backups.open_read(project_id, backup_id).await,
        UNREADABLE,
    )?;
    let bytes = or_tell(tar.metadata().await.map_err(Error::from), UNREADABLE)?.len();
    const REFUSED: &str = "the database's machine did not take the backup: try again shortly";
    let socket = or_tell(connect_agent_socket((db.vm_ip.as_str(), 80)).await, REFUSED)?;
    let (agent, done) = or_tell(ask(socket, &db, bytes).await, REFUSED)?;
    push(tar, agent).await?;
    Ok(done)
}

/// Ask the agent on `socket` to take a backup of `bytes`: where to send it, and what its `ok` will mean.
async fn ask(
    socket: TcpStream,
    db: &DbReach,
    bytes: u64,
) -> anyhow::Result<(impl AsyncRead + AsyncWrite + Unpin + use<>, Restored)> {
    let said = jkbase_common::DB_RESTORE_BYTES_QUERY;
    let (path, proto) = (
        format!("/_jkbase/db/restore?{said}{bytes}"),
        "jkbase-db-restore",
    );
    let (agent, headers) = upgrade_agent(socket, db, &path, proto).await?;
    let done = if headers.contains_key(jkbase_common::DB_RESTORE_REPEATS_HEADER) {
        Restored::Yes
    } else {
        Restored::MaybeSkipped
    };
    Ok((agent, done))
}

fn not_awake(e: WakeError) -> Failed {
    let told = match &e {
        WakeError::OverQuota(_) => "the project is over its quota",
        WakeError::Gone(_) => "the project has nothing deployed: deploy it, then restore again",
        WakeError::RateLimited(_) => {
            "the database's machine failed to start a moment ago: try again shortly"
        }
        WakeError::Unavailable(_) => {
            "the database's machine did not start: if the database was dropped, deploy the \
             project first"
        }
    };
    failed(told, anyhow::anyhow!("wake project: {e:?}"))
}

/// Send `tar` to the `agent` and read how it went: one line, `ok` or `err: …`.
async fn push(
    mut tar: impl AsyncRead + Unpin,
    mut agent: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<(), Failed> {
    let mut buf = vec![0u8; 64 * 1024];
    let sent = async {
        loop {
            let n = match tar.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                // Not heard out: the agent waits for the rest. Hung up on, it refuses the part.
                Err(e) => return Err(failed(UNREADABLE, e)),
            };
            if let Err(e) = agent.write_all(&buf[..n]).await {
                return Ok(Err(Error::from(e).context("stream backup to agent")));
            }
        }
        // Half-close the write half → the agent sees a clean EOF for the tar, processes it, then
        // writes its status line back on the still-open read half.
        Ok(agent.shutdown().await.context("half-close restore push"))
    }
    .await?;
    // Also when the tar didn't all go: an agent whose disk is full says so, and hangs up.
    let mut answer = Vec::new();
    let read = (&mut agent)
        .take(ANSWER_BYTES)
        .read_to_end(&mut answer)
        .await;
    let answer = printable(&answer);
    if !answer.is_empty() && answer != "ok" {
        let said = answer.strip_prefix("err: ").unwrap_or(&answer);
        return Err(failed(
            format!("the database's machine said: {said}"),
            anyhow::anyhow!("agent restore: {answer}"),
        ));
    }
    or_tell(
        sent,
        "the connection to the database's machine broke while the backup was being sent",
    )?;
    if answer.is_empty() {
        let cause = read.map_or_else(Error::from, |_| Error::msg("agent restore: no response"));
        let told = "the database's machine did not say how it ended";
        return Err(failed(told, cause));
    }
    Ok(())
}

/// `bytes`, whoever wrote them, as one short line safe on any terminal.
fn printable(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    let safe = |c: char| match c {
        ' '..='~' => c,
        c if c.is_whitespace() => ' ',
        _ => '?',
    };
    let mut line: String = text.chars().take(ANSWER_SHOWN).map(safe).collect();
    if text.chars().nth(ANSWER_SHOWN).is_some() {
        line.push_str("...");
    }
    line
}

/// Log how a restore ended, and put it on record. A placed backup that was restored stops waiting.
fn end(store: &Store, project_id: &str, row: &DbRestore, done: Result<Restored, Failed>) {
    let backup_id = &row.backup_id;
    let outcome = match &done {
        Ok(Restored::MaybeSkipped) => {
            // A placed backup goes on waiting: its owner is told to restore it again.
            warn!(project = %project_id, backup = %backup_id, "managed-db restore ended, but may have been skipped: the VM runs an older agent, until its next deploy");
            Ok(Restored::MaybeSkipped)
        }
        Ok(Restored::Yes) => {
            info!(project = %project_id, backup = %backup_id, "managed-db restore complete");
            if let Err(e) = store.record_db_restored(project_id, backup_id) {
                warn!(project = %project_id, backup = %backup_id, error = %e, "restore not recorded: a backup placed by restore-db stays until it is restored again");
            }
            Ok(Restored::Yes)
        }
        Err(f) => {
            warn!(project = %project_id, backup = %backup_id, error = %format!("{:#}", f.cause), "managed-db restore failed");
            Err(f.told.as_str())
        }
    };
    if let Err(e) = store.end_db_restore(project_id, &row.restore_id, outcome) {
        warn!(project = %project_id, backup = %backup_id, error = %e, "how the restore ended is not on record: it shows as running until the next restart");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::{PlacedBackup, Project, ProjectState, RestoreStart, RestoreStatus};

    fn begin(store: &Store) -> DbRestore {
        match store.begin_db_restore("p", "t", "b").unwrap() {
            RestoreStart::Started(row) => row,
            other => panic!("{other:?}"),
        }
    }

    /// Else it would be kept for ever, and the owner told nothing.
    #[test]
    fn the_end_is_on_record_and_a_placed_backup_restored_waits_no_more() {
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
        let last = || store.last_db_restore("p").unwrap().unwrap();

        let cause = Error::msg("open /var/secret/path: 10.0.0.7");
        end(&store, "p", &begin(&store), Err(failed("told", cause)));
        assert!(waits());
        assert_eq!(last().status, RestoreStatus::Failed);
        assert_eq!(last().reason.as_deref(), Some("told"), "never the cause");

        end(&store, "p", &begin(&store), Ok(Restored::MaybeSkipped));
        assert!(waits(), "to be restored again");
        assert!(last().maybe_skipped);

        end(&store, "p", &begin(&store), Ok(Restored::Yes));
        assert!(!waits());
        assert!(!last().maybe_skipped);
        assert_eq!(last().status, RestoreStatus::Done);
    }

    /// Asleep, the VM would drop the restore midway and finish it at the next wake.
    #[tokio::test]
    async fn the_vm_is_held_awake_for_the_whole_restore_and_no_longer() {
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
        store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
        store
            .set_db_backup_status("p", "b", BackupStatus::Complete, 1, "")
            .unwrap();
        store.set_db_splice_secret("p", "s").unwrap();
        let logs = jkbase_control::logstore::LogStore::new(dir.path().join("logs"));
        let platform = crate::platform::PlatformState::for_test(dir.path(), store.clone());
        let relays = jkbase_proxy::db_relay::DbRelayRegistry::new();
        let ctx = DbBackupCtx {
            platform: std::sync::Arc::new(tokio::sync::Mutex::new(platform)),
            routing: Default::default(),
            domains: Default::default(),
            shipper: crate::log_shipper::LogShipper::new(logs, dir.path().join("cursors")),
            store: store.clone(),
            backups: std::sync::Arc::new(crate::db_backup_store::BackupStore::new(dir.path())),
            backup_sem: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            offsite: None,
            relays: relays.clone(),
        };
        let soon = Duration::from_secs(10);
        let ended = async || {
            let last = store.last_db_restore("p").unwrap().unwrap();
            assert_eq!(last.status, RestoreStatus::Failed);
            assert_eq!(relays.conn_count("p"), 0, "released");
            last.reason.unwrap()
        };
        let start = || tokio::spawn(run_db_restore(ctx.clone(), "p".into(), begin(&store)));
        let held = async || {
            let held = async {
                while relays.conn_count("p") == 0 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(soon, held).await.expect("not held");
        };

        // It gets no further than waking the VM while the platform is locked.
        let locked = ctx.platform.clone().lock_owned().await;
        let run = start();
        held().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(relays.conn_count("p"), 1);
        drop(locked);
        tokio::time::timeout(soon, run).await.unwrap().unwrap();
        let reason = ended().await;
        assert!(
            reason.contains("machine did not start") || reason.contains("nothing deployed"),
            "{reason}"
        );

        // The project deleted, or the server draining.
        let locked = ctx.platform.clone().lock_owned().await;
        let run = start();
        held().await;
        assert_eq!(relays.cancel_project("p"), 1);
        tokio::time::timeout(soon, run).await.unwrap().unwrap();
        assert!(ended().await.starts_with("it was stopped"));
        drop(locked);

        // It is on the owner's quota.
        let quota = store.get_tenant_quota("t").unwrap().warm_vm_max;
        let _others: Vec<_> = (0..quota)
            .map(|n| {
                hold_db_vm_warm(
                    &relays,
                    &format!("p{n}"),
                    owner_charge(&store, "p").unwrap().as_ref(),
                )
            })
            .collect();
        run_db_restore(ctx.clone(), "p".into(), begin(&store)).await;
        let reason = ended().await;
        assert!(
            reason.contains("warm database VM quota is in use"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn a_hold_ends_with_a_restore_that_panics_or_hangs() {
        let relays = jkbase_proxy::db_relay::DbRelayRegistry::new();
        for panics in [true, false] {
            let (hold, _) = hold_db_vm_warm(&relays, "p", None).unwrap();
            let restore = async move {
                let _hold = hold;
                assert!(!panics);
                std::future::pending().await
            };
            to_an_end(Duration::from_millis(20), restore)
                .await
                .unwrap_err();
            assert_eq!(relays.conn_count("p"), 0);
        }
    }

    #[tokio::test]
    async fn a_restore_that_hangs_or_panics_ends() {
        let soon = Duration::from_millis(20);
        let hung = to_an_end(soon, std::future::pending()).await.unwrap_err();
        assert_eq!(hung.told, "it took too long, and was given up");
        let panics = async { panic!("at the server's internals") };
        let told = to_an_end(DEADLINE, panics).await.unwrap_err().told;
        assert_eq!(told, "the server failed while restoring");
        assert!(
            to_an_end(DEADLINE, async { Ok(Restored::Yes) })
                .await
                .is_ok()
        );
    }

    #[test]
    fn a_wake_that_fails_tells_nothing_of_this_machine() {
        let internal = || "10.0.0.7 /var/jkbase".to_string();
        for e in [
            WakeError::OverQuota(internal()),
            WakeError::Gone(internal()),
            WakeError::RateLimited(internal()),
            WakeError::Unavailable(internal()),
        ] {
            let f = not_awake(e);
            assert!(!f.told.contains("10.0.0.7") && !f.told.contains("/var"));
            assert!(format!("{:#}", f.cause).contains("10.0.0.7"));
        }
    }

    /// What `push` tells of a guest that reads all of `tar`, then answers `answer`.
    async fn answered(answer: &[u8]) -> Result<(), String> {
        let (ours, mut guest) = tokio::io::duplex(64);
        let answer = answer.to_vec();
        let agent = tokio::spawn(async move {
            let mut got = Vec::new();
            guest.read_to_end(&mut got).await.unwrap();
            // The bound may hang up on it.
            let _ = guest.write_all(&answer).await;
            got
        });
        let tar = vec![7u8; 1000];
        let done = push(&tar[..], ours).await.map_err(|f| f.told);
        assert_eq!(agent.await.unwrap(), tar);
        done
    }

    #[tokio::test]
    async fn the_guests_answer_is_bounded_and_safe_to_print() {
        assert_eq!(answered(b"ok\n").await, Ok(()));
        let told = |s: &str| Err(format!("the database's machine said: {s}"));
        assert_eq!(answered(b"err: disk full\n").await, told("disk full"));
        assert_eq!(
            answered(b"err: \x1b[2J\x07a\r\nb\xff\xe2\x80\xae\n").await,
            told("?[2J?a  b??")
        );
        assert_eq!(answered(b"okay").await, told("okay"));
        let endless = answered(&vec![b'x'; 1 << 20]).await.unwrap_err();
        assert!(endless.len() < ANSWER_SHOWN + 50 && endless.ends_with("x..."));
        let silent = "the database's machine did not say how it ended";
        for nothing in [&b""[..], b" \n"] {
            assert_eq!(answered(nothing).await, Err(silent.to_string()));
        }
    }

    /// The guest waits for the rest, as the real one does: heard out, both would wait.
    #[tokio::test]
    async fn a_backup_file_that_cannot_be_read_ends_it_at_once() {
        struct BadDisk;
        impl AsyncRead for BadDisk {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::other("bad sector")))
            }
        }
        let (ours, mut guest) = tokio::io::duplex(1 << 20);
        let tar = tokio::io::repeat(7).take(100_000).chain(BadDisk);
        let pushed = tokio::time::timeout(Duration::from_secs(10), push(tar, ours));
        let f = pushed.await.expect("it hangs").unwrap_err();
        assert_eq!(f.told, UNREADABLE);
        assert!(format!("{:#}", f.cause).contains("bad sector"));
        let mut got = Vec::new();
        guest.read_to_end(&mut got).await.unwrap();
        assert_eq!(got.len(), 100_000, "and the guest is hung up on");
    }

    #[tokio::test]
    async fn an_older_agents_ok_is_not_taken_for_a_restore() {
        let repeats = format!("{}: 1\r\n", jkbase_common::DB_RESTORE_REPEATS_HEADER);
        for (header, done) in [
            (repeats.as_str(), Restored::Yes),
            ("", Restored::MaybeSkipped),
        ] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let socket = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
            let (mut guest, _) = l.accept().await.unwrap();
            let answer = format!(
                "HTTP/1.1 101 X\r\nconnection: upgrade\r\nupgrade: jkbase-db-restore\r\n{header}\r\n"
            );
            guest.write_all(answer.as_bytes()).await.unwrap();
            let db = DbReach {
                vm_ip: "x".into(),
                splice_secret: "secret".into(),
            };
            let (_, said) = ask(socket, &db, 17).await.unwrap();
            assert_eq!(said, done);
            // And it was told how much comes.
            let mut asked = [0; 64];
            let n = guest.read(&mut asked).await.unwrap();
            assert!(asked[..n].starts_with(b"GET /_jkbase/db/restore?bytes=17 HTTP/1.1"));
        }
    }

    /// Over a real socket, where hanging up on unread data resets the connection.
    #[tokio::test]
    async fn a_guest_that_stops_midway_is_still_heard() {
        for (answer, told) in [
            (
                &b"err: no space left\n"[..],
                "the database's machine said: no space left",
            ),
            (
                b"",
                "the connection to the database's machine broke while the backup was being sent",
            ),
            // Not all of it arrived, whatever the guest says.
            (
                b"ok\n",
                "the connection to the database's machine broke while the backup was being sent",
            ),
        ] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let guest = tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                s.read_exact(&mut [0u8; 1000]).await.unwrap();
                s.write_all(answer).await.unwrap();
            });
            let ours = tokio::net::TcpStream::connect(addr).await.unwrap();
            let tar = tokio::io::repeat(7).take(64 << 20);
            assert_eq!(push(tar, ours).await.unwrap_err().told, told);
            guest.await.unwrap();
        }
    }
}
