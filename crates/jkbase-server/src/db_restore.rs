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
//! - **A damaged file never reaches the engine.** It is held against its checksum before the VM is
//!   even woken, and again as it is sent, from the same open file: the end is held back until all of
//!   it proved good, and the agent touches nothing before the end. So a restore that ends with the
//!   [`Altered`] file, or one that can't be read, has left the database as it was.
//! - **The VM stays awake for all of it** ([`held_awake`]): one asleep would let the restore fail here,
//!   and finish it at the next wake.
//! - **Every restore ends**: one that hangs at a deadline, one that panics, and one the server's
//!   own end cut off at the next boot ([`CUT_OFF`]). A row left running would refuse all later ones.

use crate::db_admin::{hold_db_vm_warm, hold_refused, owner_charge};
use crate::db_backup_check::{self, Found, Look};
use crate::db_ops::{DbBackupCtx, connect_agent_socket, now_ms, upgrade_agent};
use crate::wake::wake_db_reach;
use anyhow::{Context, Error};
use jkbase_control::store::{BackupStatus, DbBackup, DbRestore, Restored, Store};
use jkbase_proxy::{DbReach, WakeError};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{info, warn};

/// How much of the agent's answer is read, and how much of that the owner is shown.
const ANSWER_BYTES: u64 = 4096;
const ANSWER_SHOWN: usize = 200;

/// Why a restore failed that was running when the server went.
pub(crate) const CUT_OFF: &str = "the server restarted before the restore ended. If all of the \
    backup had arrived, the database's machine finishes restoring it";
const STOPPED: &str = "it was stopped: the server is restarting, the project was deleted, or it \
    went over its monthly bandwidth cap. If all of the backup had arrived, the database's machine \
    finishes restoring it when it next runs";
const TOO_LATE: &str = "it took too long, and was given up. If all of the backup had arrived, the \
    database's machine finishes restoring it";

const UNREADABLE: &str = "the server could not read the backup's file, and changed nothing: try \
    again, or restore another backup";
const SERVER: &str = "the server could not read its records";

/// A failed restore.
#[derive(Debug)]
struct Failed {
    /// For the owner. Nothing of this machine's own in it.
    told: String,
    /// For the log.
    cause: Error,
}

/// The file is not, or no longer, what was to be sent.
#[derive(Debug)]
struct Altered;

impl std::fmt::Display for Altered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the backup's file read otherwise as it was sent than when it was checked")
    }
}

impl std::error::Error for Altered {}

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
    let done = to_an_end(limit(&store, &project, &backup), async move {
        held_awake(&ctx, &project, drive(&ctx, &project, &backup)).await
    })
    .await;
    end(&store, &project_id, &row, done);
}

/// How long restoring the backup may take. One whose row can't be read fails at once.
fn limit(store: &Store, project_id: &str, backup_id: &str) -> Duration {
    let row = store.get_db_backup(project_id, backup_id).ok().flatten();
    jkbase_common::db_restore_limit(row.map_or(0, |b| b.size_bytes))
}

/// Run `restore` until it ends, by itself or not.
async fn to_an_end(
    deadline: Duration,
    restore: impl Future<Output = Result<Restored, Failed>> + Send + 'static,
) -> Result<Restored, Failed> {
    // A task of its own, whose panic is a result here.
    match tokio::spawn(tokio::time::timeout(deadline, restore)).await {
        Ok(Ok(done)) => done,
        Ok(Err(late)) => Err(failed(TOO_LATE, late)),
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
            STOPPED,
            Error::msg("keep-warm hold cancelled"),
        )),
    }
}

/// Resolve the backup, check its file, wake the VM, and push the tar to the agent, which untars it
/// in-guest and respawns rhypedb.
async fn drive(ctx: &DbBackupCtx, project_id: &str, backup_id: &str) -> Result<Restored, Failed> {
    let backup = or_tell(ctx.store.get_db_backup(project_id, backup_id), SERVER)?;
    let Some(backup) = backup.filter(|b| b.status == BackupStatus::Complete) else {
        let gone = Error::msg("no longer a complete backup");
        return Err(failed("the backup is no longer there", gone));
    };
    let deployed = or_tell(ctx.store.get_db_splice_secret(project_id), SERVER)?;
    or_tell(
        deployed.context("no reach-plane secret"),
        "the project has no database deployed: deploy it, then restore again",
    )?;
    let tar = checked(ctx, &backup).await?;
    let bytes = or_tell(tar.metadata().await.map_err(Error::from), UNREADABLE)?.len();
    let db = wake_db_reach(
        project_id,
        ctx.platform.clone(),
        ctx.routing.clone(),
        ctx.domains.clone(),
        ctx.shipper.clone(),
    )
    .await
    .map_err(not_awake)?;
    const REFUSED: &str = "the database's machine did not take the backup: try again shortly";
    let socket = or_tell(connect_agent_socket((db.vm_ip.as_str(), 80)).await, REFUSED)?;
    or_tell(cut_when_dropped(&socket), REFUSED)?;
    let (agent, done) = or_tell(ask(socket, &db, bytes).await, REFUSED)?;
    let sent = push(tar, bytes, backup.sha256.as_deref(), agent).await;
    if sent.as_ref().is_err_and(|f| f.cause.is::<Altered>()) {
        // Is it the file, for good? Then that is what the owner is told.
        checked(ctx, &backup).await?;
    }
    sent.map(|()| done)
}

/// `backup`'s file, open at its start, if it is what was stored. What was found is put on record.
async fn checked(ctx: &DbBackupCtx, backup: &DbBackup) -> Result<tokio::fs::File, Failed> {
    let at = now_ms();
    let found = db_backup_check::look(&ctx.backups, backup, Look::Bytes).await;
    match or_tell(found, UNREADABLE)? {
        Found::Sound(tar) => {
            db_backup_check::record(&ctx.store, backup, at, None);
            Ok(tar)
        }
        Found::Away(why) => Err(failed(UNREADABLE, Error::msg(why))),
        Found::Damaged(damage) => {
            db_backup_check::record(&ctx.store, backup, at, Some(&damage));
            let told = ctx.store.damaged_backup_told(backup);
            Err(failed(
                format!("{told}. This restore changed nothing"),
                Error::msg(damage.why),
            ))
        }
    }
}

/// Have the agent on `socket` see an error, not an end, when we let go of it before the archive's
/// end: one that doesn't know how long that is takes any end for it. Once it has answered, it
/// doesn't look any more.
fn cut_when_dropped(socket: &TcpStream) -> anyhow::Result<()> {
    socket2::SockRef::from(socket)
        .set_linger(Some(Duration::ZERO))
        .context("set the restore socket's linger")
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

/// Send `tar`, `bytes` long and, if known, of `sha256`, to the `agent`, and read how it went: one
/// line, `ok` or `err: …`. If it proves to be anything else, its end is not sent ([`Altered`]).
async fn push(
    mut tar: impl AsyncRead + Unpin,
    bytes: u64,
    sha256: Option<&str>,
    mut agent: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<(), Failed> {
    // What was read last waits in `held` until more is, or all proved good.
    let (mut held, mut next) = (Vec::new(), vec![0u8; 64 * 1024]);
    let (mut sha, mut total) = (Sha256::new(), 0u64);
    let broke = |e| Error::from(e).context("stream backup to agent");
    let sent = async {
        loop {
            let n = match tar.read(&mut next).await {
                Ok(0) => break,
                Ok(n) => n,
                // Not heard out: the agent waits for the rest. Hung up on, it refuses the part.
                Err(e) => return Err(failed(UNREADABLE, e)),
            };
            if let Err(e) = agent.write_all(&held).await {
                return Ok(Err(broke(e)));
            }
            held.clear();
            held.extend_from_slice(&next[..n]);
            sha.update(&held);
            total += n as u64;
        }
        let sha: String = sha.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if total != bytes || sha256.is_some_and(|stored| stored != sha) {
            return Err(failed(UNREADABLE, Altered));
        }
        if let Err(e) = agent.write_all(&held).await {
            return Ok(Err(broke(e)));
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
mod tests;
