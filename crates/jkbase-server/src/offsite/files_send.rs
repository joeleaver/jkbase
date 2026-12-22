//! Sending a project's local object-store files off-host (docs/cold-storage-tier-design.md,
//! "The life of a copy"): each queued version's segments, one sealed file each, then naming
//! the version in the engine. The index copies that make them restorable are
//! [`super::files_copy`]'s; this only gets the bytes there, under the limit, crash-safe. Every project's local files
//! are sent: the object store is always backed up, opted in or not (`offsite_backup` gates
//! only the data disks).
//!
//! Per project pass, under its write gate (`try_enter`: never waits, never enters while a
//! delete drains or is queued, and lets go at once when one starts draining, at any step):
//!
//! 1. The generation is read under the gate before any data is taken (P0-KEY-2), and only a
//!    confirmed data key seals (P0-KEY-1, [`keys::sealing_key`]): a missing one is minted and
//!    the project waits for the round's control-store copy to confirm it.
//! 2. Uploads a dead sender left pending are resolved at the provider ([`files_resolve`]), a
//!    bounded batch per pass. On the incarnation's first pass in this process the engine's
//!    sent files are swept, a bounded page at a time ([`files_ledger::sweep_page`]): what a
//!    crash left uncounted reaches the tail, and nothing is sent until the sweep is done.
//!    Versions let go of while live are released once they no longer are. Then the outbox
//!    goes to the ledger ([`files_ledger`]).
//! 3. Versions oldest change first. Each books its sealed bytes against its owner's limit
//!    BEFORE the first byte; a refusal ends the pass, as skipping to younger versions would
//!    starve the oldest. Each segment gets a fresh random file id (`o/<ObjectId>`, never the
//!    segment id), journalled with its sealed size before its first byte, and is sealed
//!    unencoded (exact size up front, no compression side channel) and streamed from a pinned
//!    local read.
//! 4. The engine names the version only if it still may (`born <= change`, newer than the
//!    named one, not remote). Then the outbox goes to the ledger, then the named total, then
//!    the booking is given back. A version let go of unnamed (a delete's drain, an error, a
//!    segment an overwrite reclaimed) has its files counted first
//!    ([`files_ledger::let_go`], P0-LED-2); if that fails the booking is kept.
//!
//! **Who sends.** One sender, on the off-host job's own low-priority thread, one pass at a
//! time; reservations are reset at its start ([`FilesState`]). Passes are bounded
//! ([`SendLimits`]) and a round resumes at the project after the last it reached, so no
//! tenant's churn holds every other project's files back.

use super::files_ledger::{Held, hand_over, let_go, sweep_page};
use super::files_resolve::{Resolved, resolve};
use super::now_unix;
use crate::objectstore_service::ObjectStoreService;
use crate::slow_remote::keys::{self, MoverKeys};
use anyhow::{Context, Result};
use jkbase_backup::record::encoding_name;
use jkbase_backup::{FileRef, FileRole, Sender};
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::{LedgerOwner, Store};
use jkbase_objectstore::{BackupJob, MarkOutcome, ObjectError, ObjectStore, SegRef, SentSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio_util::io::StreamReader;
use tracing::{info, warn};

/// Versions read from the queue per index read.
const BATCH: usize = 64;
/// Versions failing in a row that end a pass: the provider is likely down.
const MAX_FAILURES_IN_A_ROW: u64 = 3;
/// Longest one round's passes take, all projects together; the next round resumes after.
const ROUND_WALL: Duration = Duration::from_secs(30 * 60);
/// Versions let go of while live, per incarnation, kept to release once they no longer are;
/// past it the incarnation is swept again instead.
const MAX_LOOSE: usize = 256;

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

    fn tag(&self) -> String {
        format!("{}\0{}", self.id, self.generation)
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
    /// The ledger's tail or named total moved: its control-store copy is due.
    pub(crate) ledger: bool,
}

/// The sender's memory across rounds.
#[derive(Debug, Default)]
pub(crate) struct FilesState {
    started: bool,
    /// Incarnations ([`Incarnation::tag`]) swept this process.
    settled: HashSet<String>,
    /// Where an unfinished sweep resumes, by incarnation.
    sweeps: HashMap<String, String>,
    /// Versions let go of while live, by incarnation: their files stay for the retry, and go
    /// to the outbox once the version is neither live nor named.
    loose: HashMap<String, Vec<BackupJob>>,
    /// Where the next round starts: the first project id after this one.
    after: Option<String>,
}

/// Why a round left a project for later.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoundReport {
    pub(crate) passes: u64,
    /// A project's data key is pending: the round's control-store copy must confirm it.
    pub(crate) keys_pending: bool,
    /// A pass moved the ledger: the control-store copy should carry it promptly.
    pub(crate) ledger_changed: bool,
}

/// One round over every project, one bounded pass each, resuming after the last project the
/// previous round reached.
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
                report.ledger_changed |= pass.ledger;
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
/// project (deleting, gone, no store) an empty report.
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
    // Under the gate: the row and its generation as of now (P0-KEY-2).
    let Some(project) = ctx.control.get_project(pid)? else {
        return Ok(Some(SendReport::default()));
    };
    let Some(generation) = project.generation.clone() else {
        return Ok(Some(SendReport::default()));
    };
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

/// What a pass's first steps (module docs, step 2) found.
struct Prepared {
    resolved: Resolved,
    ledger: bool,
    /// Nothing is left to resolve or sweep: versions may be sent.
    ready: bool,
}

/// Step 2: resolve, sweep, release, hand over. Cut anywhere by a delete's drain: each step is
/// one engine or ledger write, and what a cut leaves uncounted the delete counts.
async fn prepare(
    ctx: FilesCtx<'_>,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    state: &mut FilesState,
) -> Result<Prepared> {
    let resolved = resolve(ctx.control, ctx.sender, store, inc, key)
        .await
        .context("resolving pending uploads")?;
    let (mut ledger, mut ready) = (resolved.counted > 0, !resolved.more);
    let tag = inc.tag();
    if !state.settled.contains(&tag) {
        let began = Instant::now();
        let mut after = state.sweeps.remove(&tag);
        loop {
            let (next, counted) = sweep_page(ctx.control, store, inc, after.as_deref()).await?;
            ledger |= counted;
            match next {
                None => {
                    state.settled.insert(tag.clone());
                    break;
                }
                Some(n) if began.elapsed() >= ctx.limits.wall => {
                    state.sweeps.insert(tag.clone(), n);
                    ready = false;
                    break;
                }
                Some(n) => after = Some(n),
            }
        }
    }
    if let Some(jobs) = state.loose.remove(&tag) {
        let mut kept = Vec::new();
        for job in jobs {
            store.release_job(&job).await?;
            // Still live and unnamed: its files wait for the retry, counted.
            if !store.job_uploads(&job, now_unix()).await?.is_empty() {
                kept.push(job);
            }
        }
        if !kept.is_empty() {
            state.loose.insert(tag, kept);
        }
    }
    ledger |= hand_over(ctx.control, store, inc).await?;
    Ok(Prepared {
        resolved,
        ledger,
        ready,
    })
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
    let mut report = SendReport::default();
    let prepared = tokio::select! {
        biased;
        _ = gate.draining() => {
            report.interrupted = true;
            return Ok(report);
        }
        p = prepare(ctx, store, inc, key, state) => p?,
    };
    report.resolved = prepared.resolved;
    report.ledger = prepared.ledger;
    if !prepared.ready {
        return Ok(report);
    }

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
                    None => {
                        report.refused = true;
                        break 'pass;
                    }
                }
            };
            let sent = tokio::select! {
                biased;
                // A delete is waiting: let go now. An upload cut off here stays journalled;
                // the let-go below counts it and every file sent for the version.
                _ = gate.draining() => None,
                s = send_version(ctx.sender, store, key, &job, &todo) => Some(s),
            };
            if let Some(Ok(Sent::Marked(outcome))) = sent {
                match hand_over(ctx.control, store, inc).await {
                    Ok(changed) => report.ledger |= changed,
                    Err(e) => {
                        // The named total may not have grown: the booking stays (P0-LED-1).
                        if let Some(h) = held {
                            h.keep();
                        }
                        return Err(e.context("handing a named version to the ledger"));
                    }
                }
                drop(held);
                in_a_row = 0;
                report.files += todo.len() as u64;
                report.bytes += bytes;
                match outcome {
                    MarkOutcome::Named => report.named += 1,
                    MarkOutcome::AlreadyNamed => {}
                    MarkOutcome::Stale => report.stale += 1,
                }
                continue;
            }
            match let_go(ctx.control, store, inc, &job).await {
                Ok(changed) => {
                    report.ledger |= changed;
                    drop(held);
                }
                Err(e) => {
                    if let Some(h) = held {
                        h.keep();
                    }
                    if sent.is_none() {
                        // Draining: the delete counts what this couldn't, before the root goes.
                        report.interrupted = true;
                        return Ok(report);
                    }
                    return Err(e.context("counting a let-go version's files"));
                }
            }
            match sent {
                None => {
                    report.interrupted = true;
                    break 'pass;
                }
                Some(Ok(_)) => {
                    // A segment an overwrite reclaimed: the tenant's change, not a failure.
                    report.stale += 1;
                }
                Some(Err(e)) => {
                    in_a_row += 1;
                    report.failed += 1;
                    warn!(project = %inc.id, bucket = %job.bucket, error = %format!("{e:#}"),
                        "off-host files: a version failed to send; retried next pass");
                    // Its uploads, kept while live, go to the outbox once it no longer is.
                    let tag = inc.tag();
                    let loose = state.loose.entry(tag.clone()).or_default();
                    if loose.len() < MAX_LOOSE {
                        loose.push(job);
                    } else {
                        state.settled.remove(&tag);
                    }
                }
            }
        }
    }
    Ok(report)
}

/// How one version's send ended.
enum Sent {
    /// Every segment off-host and the engine asked to name it.
    Marked(MarkOutcome),
    /// A segment's bytes were reclaimed (the tenant overwrote or deleted the key): the version
    /// can't be named.
    Gone,
}

/// Send `todo`, the segments of `job` not yet off-host, then name it (module docs, steps 3
/// and 4). The caller holds the booking and hands over or lets go after.
async fn send_version(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    todo: &[&SegRef],
) -> Result<Sent> {
    for seg in todo {
        if !send_segment(sender, store, key, job, seg).await? {
            return Ok(Sent::Gone);
        }
    }
    Ok(Sent::Marked(store.mark_sent(job).await?))
}

/// Upload one segment as a new file: journalled under a fresh id, with the size it seals to,
/// before its first byte. `Ok(false)` if its bytes were reclaimed: nothing was sent.
async fn send_segment(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    seg: &SegRef,
) -> Result<bool> {
    let id = ObjectId::random();
    let sealed = jkbase_seal::sealed_len(seg.size)?;
    store
        .begin_segment_send(job, &seg.id, &id.to_hex(), sealed)
        .await?;
    let src = match store.local_source(seg).await {
        Ok(src) => src,
        Err(e) => {
            // Nothing read: no byte can be at the provider.
            store.abandon_segment_send(&seg.id).await?;
            return match e {
                ObjectError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => Ok(false),
                e => Err(e.into()),
            };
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
    Ok(true)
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
