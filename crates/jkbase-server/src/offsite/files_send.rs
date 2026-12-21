//! Sending a project's local object-store files off-host (docs/cold-storage-tier-design.md,
//! "The life of a copy"): each queued version's segments, one sealed file each, then naming
//! the version in the engine. The index copies that make them restorable are a later step;
//! this only gets the bytes there, under the limit, crash-safe.
//!
//! Per project pass, under its write gate (`try_enter`: never waits, never enters while a
//! delete drains or is queued, and lets go at once when one starts draining):
//!
//! 1. The generation is read under the gate before any data is taken (P0-KEY-2), and only a
//!    confirmed data key seals (P0-KEY-1, [`keys::sealing_key`]): a missing one is minted and
//!    the project waits for the round's control-store copy to confirm it.
//! 2. Uploads a dead sender left pending are resolved at the provider ([`files_resolve`]),
//!    and on the incarnation's first pass (or after one that failed a version) the engine
//!    settles uploads nothing will name. Then the outbox goes to the ledger ([`files_ledger`]).
//! 3. Versions oldest change first. Each books its sealed bytes against its owner's limit
//!    BEFORE the first byte; a refusal ends the pass, as skipping to younger versions would
//!    starve the oldest. Each segment gets a fresh random file id (`o/<ObjectId>`, never the
//!    segment id), journalled before its first byte, and is sealed unencoded (exact size up
//!    front, no compression side channel) and streamed from a pinned local read.
//! 4. The engine names the version only if it still may (`born <= change`, newer than the
//!    named one, not remote). Then the outbox goes to the ledger, then the named total, then
//!    the booking is given back.
//!
//! **Who sends.** One sender, on the off-host job's own low-priority thread, one pass at a
//! time; reservations are reset at its start ([`FilesState`]). Passes are bounded
//! ([`SendLimits`]) and a round resumes at the project after the last it reached, so no
//! tenant's churn holds every other project's files back.

use super::files_ledger::{Held, hand_over};
use super::files_resolve::{Resolved, resolve};
use crate::objectstore_service::ObjectStoreService;
use crate::slow_remote::keys::{self, MoverKeys};
use anyhow::{Context, Result};
use jkbase_backup::record::encoding_name;
use jkbase_backup::{FileRef, FileRole, Sender};
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::{LedgerOwner, Project, Store};
use jkbase_objectstore::{BackupJob, MarkOutcome, ObjectStore, SegRef, SentSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio_util::io::StreamReader;
use tracing::{info, warn};

/// Versions read from the queue per index read.
const BATCH: usize = 64;
/// Versions failing in a row that end a pass: the provider is likely down.
const MAX_FAILURES_IN_A_ROW: u64 = 3;
/// Longest one round's passes take, all projects together; the next round resumes after.
const ROUND_WALL: Duration = Duration::from_secs(30 * 60);

/// Whose local files are sent: projects opted in to off-host backups. The one place this is
/// decided.
pub(crate) fn sends_files(p: &Project) -> bool {
    p.offsite_backup
}

/// How much one project's pass may do before the next project's turn. Checked between
/// versions: one already sending finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SendLimits {
    pub(crate) versions: u64,
    /// Sealed bytes sent.
    pub(crate) bytes: u64,
    pub(crate) wall: Duration,
}

impl Default for SendLimits {
    fn default() -> Self {
        Self {
            versions: 1_000,
            bytes: 4 << 30,
            wall: Duration::from_secs(5 * 60),
        }
    }
}

/// The incarnation a pass sends for: read under the gate, carried by every ledger write so a
/// stale pass can't book onto a recreated slug.
#[derive(Debug, Clone)]
pub(crate) struct Incarnation {
    pub(crate) id: String,
    pub(crate) generation: String,
    pub(crate) tenant: Option<String>,
}

impl Incarnation {
    pub(crate) fn owner(&self) -> LedgerOwner<'_> {
        LedgerOwner::of(self.tenant.as_deref(), &self.id)
    }
}

/// What a pass needs besides the project's store.
#[derive(Clone, Copy)]
pub(crate) struct FilesCtx<'a> {
    pub(crate) control: &'a Store,
    pub(crate) sender: &'a Sender,
    pub(crate) limits: SendLimits,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SendReport {
    pub(crate) resolved: Resolved,
    /// Versions named, and the files and sealed bytes sent for them.
    pub(crate) named: u64,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    /// Versions a tenant's change made unnameable mid-send: their files went to the outbox.
    pub(crate) stale: u64,
    pub(crate) failed: u64,
    /// The owner's limit refused the next version.
    pub(crate) refused: bool,
    /// A delete began draining the project.
    pub(crate) interrupted: bool,
}

/// The sender's memory across rounds.
#[derive(Debug, Default)]
pub(crate) struct FilesState {
    started: bool,
    /// Incarnations (`id\0generation`) whose dead-sender uploads are settled this process.
    settled: HashSet<String>,
    /// Where the next round starts: the first project id after this one.
    after: Option<String>,
}

/// Why a round left a project for later.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoundReport {
    pub(crate) passes: u64,
    /// A project's data key is pending: the round's control-store copy must confirm it.
    pub(crate) keys_pending: bool,
}

/// One round over every project that [`sends_files`], one bounded pass each, resuming after
/// the last project the previous round reached.
pub(crate) async fn files_round(
    ctx: FilesCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut FilesState,
) -> Result<RoundReport> {
    if !state.started {
        // Nothing is in flight before the (only) sender's first pass.
        ctx.control.reset_backup_reservations()?;
        state.started = true;
    }
    let mut ids: Vec<String> = ctx
        .control
        .list_projects()?
        .into_iter()
        .filter(sends_files)
        .map(|p| p.id)
        .collect();
    ids.sort_unstable();
    let start = state
        .after
        .as_ref()
        .map_or(0, |a| ids.partition_point(|id| id <= a));
    let n = start.min(ids.len());
    ids.rotate_left(n);
    let began = Instant::now();
    let mut report = RoundReport::default();
    for pid in ids {
        if began.elapsed() >= ROUND_WALL {
            return Ok(report);
        }
        match project_pass(ctx, keys, svc, state, &pid).await {
            Ok(Some(pass)) => {
                report.passes += 1;
                log_pass(&pid, &pass);
            }
            Ok(None) => report.keys_pending = true,
            Err(e) => warn!(project = %pid, error = %format!("{e:#}"),
                "off-host files: pass failed; retried next round"),
        }
        state.after = Some(pid);
    }
    state.after = None;
    Ok(report)
}

/// `pid`'s pass, if it may run: `Ok(None)` when its data key isn't confirmed yet, a skipped
/// project (deleting, gone, opted out, no store) an empty report.
async fn project_pass(
    ctx: FilesCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut FilesState,
    pid: &str,
) -> Result<Option<SendReport>> {
    let Some(gate) = svc.gates().try_enter(pid) else {
        return Ok(Some(SendReport::default()));
    };
    // Under the gate: the row, its generation and its opt-in as of now (P0-KEY-2).
    let Some(project) = ctx.control.get_project(pid)? else {
        return Ok(Some(SendReport::default()));
    };
    let Some(generation) = project.generation.clone() else {
        return Ok(Some(SendReport::default()));
    };
    if !sends_files(&project) {
        return Ok(Some(SendReport::default()));
    }
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(Some(SendReport::default()));
    };
    let inc = Incarnation {
        id: pid.to_string(),
        generation,
        tenant: project.tenant_id.clone(),
    };
    let out = match keys::sealing_key(ctx.control, pid, &inc.generation, keys) {
        Ok(Some(key)) => send_project(ctx, &store, &inc, &key, &gate, state)
            .await
            .map(Some),
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    };
    svc.close_store(store).await;
    out
}

/// One bounded pass over `store`'s backup queue for `inc` (module docs), holding `gate`.
pub(crate) async fn send_project(
    ctx: FilesCtx<'_>,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    gate: &ProjectWriteGuard,
    state: &mut FilesState,
) -> Result<SendReport> {
    let resolved = resolve(ctx.control, ctx.sender, store, inc, key)
        .await
        .context("resolving pending uploads")?;
    let mut report = SendReport {
        resolved,
        ..SendReport::default()
    };
    let tag = format!("{}\0{}", inc.id, inc.generation);
    if report.resolved.any() || !state.settled.contains(&tag) {
        store.settle_uploads().await?;
        state.settled.insert(tag.clone());
    }
    hand_over(ctx.control, store, inc).await?;

    let began = Instant::now();
    let mut passed: HashSet<(String, String, u64)> = HashSet::new();
    let (mut tried, mut in_a_row) = (0u64, 0u64);
    'pass: loop {
        let jobs = store.next_backup_batch(BATCH + passed.len()).await?;
        let fresh: Vec<_> = jobs
            .into_iter()
            .filter(|j| !passed.contains(&(j.bucket.clone(), j.key.clone(), j.change)))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for job in fresh {
            if tried >= ctx.limits.versions
                || report.bytes >= ctx.limits.bytes
                || began.elapsed() >= ctx.limits.wall
                || in_a_row >= MAX_FAILURES_IN_A_ROW
            {
                break 'pass;
            }
            tried += 1;
            passed.insert((job.bucket.clone(), job.key.clone(), job.change));
            let sent = tokio::select! {
                biased;
                // A delete is waiting: let go now. An upload cut off here stays pending; the
                // delete removes the store, and its booking is given back as it drops.
                _ = gate.draining() => {
                    report.interrupted = true;
                    break 'pass;
                }
                s = send_version(ctx, store, inc, key, &job) => s,
            };
            match sent {
                Ok(Sent::Refused) => {
                    report.refused = true;
                    break 'pass;
                }
                Ok(Sent::Done {
                    outcome,
                    files,
                    bytes,
                }) => {
                    in_a_row = 0;
                    report.files += files;
                    report.bytes += bytes;
                    match outcome {
                        MarkOutcome::Named => report.named += 1,
                        MarkOutcome::AlreadyNamed => {}
                        MarkOutcome::Stale => report.stale += 1,
                    }
                }
                Err(e) => {
                    in_a_row += 1;
                    report.failed += 1;
                    warn!(project = %inc.id, bucket = %job.bucket, error = %format!("{e:#}"),
                        "off-host files: a version failed to send; retried next pass");
                    // Its uploads, kept while live, are left for a settle once it changes.
                    state.settled.remove(&tag);
                }
            }
        }
    }
    Ok(report)
}

/// How one version's send ended.
enum Sent {
    /// Every segment off-host and the engine asked to name it.
    Done {
        outcome: MarkOutcome,
        files: u64,
        bytes: u64,
    },
    /// The owner's limit has no room for it: nothing sent.
    Refused,
}

/// Send `job`'s segments not yet off-host, then name it (module docs, steps 3 and 4).
async fn send_version(
    ctx: FilesCtx<'_>,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    job: &BackupJob,
) -> Result<Sent> {
    let todo: Vec<&SegRef> = job
        .segments
        .iter()
        .filter(|s| !job.uploaded.contains(&s.id))
        .collect();
    let mut bytes = 0u64;
    for s in &todo {
        bytes = bytes.saturating_add(jkbase_seal::sealed_len(s.size)?);
    }
    let held = if todo.is_empty() {
        None
    } else {
        match Held::take(ctx.control, inc.owner(), bytes, 1)? {
            Some(h) => Some(h),
            None => return Ok(Sent::Refused),
        }
    };
    let sent = async {
        for seg in &todo {
            send_segment(ctx.sender, store, key, job, seg).await?;
        }
        store.mark_sent(job).await.map_err(anyhow::Error::from)
    }
    .await;
    let outcome = match sent {
        Ok(o) => o,
        Err(e) => {
            // Still booked: the files it did send reach the tail before the booking goes.
            give_up(ctx.control, store, inc, job).await;
            return Err(e);
        }
    };
    hand_over(ctx.control, store, inc).await?;
    drop(held);
    Ok(Sent::Done {
        outcome,
        files: todo.len() as u64,
        bytes,
    })
}

/// Upload one segment as a new file: journalled under a fresh id before its first byte.
async fn send_segment(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    seg: &SegRef,
) -> Result<()> {
    let id = ObjectId::random();
    store.begin_segment_send(job, &seg.id, &id.to_hex()).await?;
    let src = match store.local_source(seg).await {
        Ok(src) => src,
        Err(e) => {
            // Nothing left: no byte can be at the provider.
            store.abandon_segment_send(&seg.id).await?;
            return Err(e.into());
        }
    };
    // An error from here on may follow an upload that landed: the row stays pending and the
    // next pass asks the provider.
    let f = sender
        .send_stream(
            key,
            id,
            StreamReader::new(src),
            seg.size,
            Encoding::None,
            FileRole::Part,
        )
        .await?;
    store
        .finish_segment_send(&seg.id, &sent_segment(&f))
        .await?;
    Ok(())
}

/// After a version failed: its uploads go to the outbox unless it is still live, and the
/// outbox to the ledger. Errors are logged; the next pass's hand-over retries.
async fn give_up(control: &Store, store: &ObjectStore, inc: &Incarnation, job: &BackupJob) {
    let res = async {
        store.release_job(job).await?;
        hand_over(control, store, inc).await
    }
    .await;
    if let Err(e) = res {
        warn!(project = %inc.id, error = %format!("{e:#}"),
            "off-host files: releasing a failed version; retried next pass");
    }
}

/// A sent file in the engine's terms.
pub(crate) fn sent_segment(f: &FileRef) -> SentSegment {
    SentSegment {
        file_id: f.id.to_hex(),
        version_id: f.version_id.clone(),
        sealed_size: f.sealed_size,
        sealed_sha256: f.sealed_sha256.clone(),
        inner_size: f.inner_size,
        encoding: encoding_name(f.encoding).to_string(),
        data_size: f.data_size,
        data_sha256: f.data_sha256.clone(),
        list: None,
    }
}

fn log_pass(pid: &str, r: &SendReport) {
    if r.named + r.stale + r.failed > 0 || r.refused || r.resolved.any() {
        info!(project = %pid, named = r.named, files = r.files, bytes = r.bytes,
            stale = r.stale, failed = r.failed, refused = r.refused,
            resolved = ?r.resolved, "off-host files: pass");
    }
}

#[cfg(test)]
#[path = "files_send_tests.rs"]
pub(super) mod tests;
