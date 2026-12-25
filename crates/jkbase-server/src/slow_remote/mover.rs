//! The mover: one pass over a project's slow objects still on local disk (design, "Customer
//! objects: `SegmentStore`"). Per object, per local segment:
//!
//! 1. A new remote segment id, and a fresh random [`ObjectId`] per target. Each copy is
//!    sealed under its own id, and each id names exactly one remote object ever.
//! 2. `add_remote_pending` with every copy's target and name, BEFORE the first byte leaves.
//!    A crash from here on leaves a row the engine's sweep turns into garbage, and the drainer
//!    deletes it by name (every version: the row may not have learned its versions yet).
//! 3. Seal the segment (a pinned engine stream, idle disk priority) to a 0600 temp file and
//!    upload it to the target as `STANDARD_IA`. Copies go in target order, one temp file at a
//!    time, so a move needs one sealed segment's worth of work dir.
//! 4. `record_remote_versions` with the version each target minted.
//!
//! Then `swap_to_remote`, which takes the new manifest only if the object is unchanged. If the
//! customer overwrote or deleted it meanwhile, the copies become garbage, and so does every
//! pending row of a move that failed or ran out of time. Nothing is retried in place: the object
//! is still queued, and the next pass starts it again from fresh ids.
//!
//! **Bounds.** A whole object must move within [`MAX_MOVE`], far under the engine's
//! `PENDING_ORPHAN_AGE` (12 h). Past that age the sweep takes a pending row for a dead mover's
//! and deletes its copies. A swap after that is refused, never pointed at copies being deleted.
//! One that runs out of time starts over at a later pass, from its first byte, so on a disk that is
//! never idle a large one would never be moved: after [`IDLE_FOR`] it is read at normal priority.
//!
//! **Fair passes.** A pass is bounded by [`PassLimits`] (objects, plaintext bytes, wall time,
//! checked between objects), so a tenant writing new keys faster than they move can't keep one
//! pass running and starve every other project. A pass that stops at a limit returns where it
//! stopped ([`MoveReport::resume`]); the next pass of that project starts after it, so the
//! objects behind it (and not just a front of failing ones) get their turn. The wiring runs
//! rounds over every project with one bounded pass each, keeping the cursors and rotating who
//! goes first in a [`Rotation`].
//!
//! **Who may move.** A pass holds the project's write gate (`try_enter`: never waits, and never
//! enters while a delete drains or is queued), and stops at once when a delete starts draining.
//! It stops too when the server does ([`MoverCtx::stop`]): the move in flight gives up and
//! discards its pending rows, so its copies go to the drainer now rather than after the
//! sweep's 12 h.
//! The project's generation is read under the gate before any data is taken (P0-KEY-2), and
//! only a confirmed data key seals (P0-KEY-1, [`keys::sealing_key`]).
//!
//! **What it never does:** free local bytes. That waits for an index backup that names the
//! swap, and a check that every copy is still at its provider, whole
//! ([`release_confirmed`](super::release::release_confirmed)).

use super::config::SlowTargets;
use super::keys::{self, MoverKeys};
use super::seal_temp::seal_stream;
use super::stats::SlowStats;
use super::{now_secs, remote_key};
use anyhow::{Context, Result, anyhow, bail};
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::Store;
use jkbase_objectstore::{
    MoveJob, ObjectStore, RemoteCopy, RemotePlacement, SegRef, SwapOutcome, new_segment_id,
};
use jkbase_s3::StorageClass;
use jkbase_seal::{DataKey, ObjectId};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Longest a single object's move may take, all its segments and copies included. Well under
/// the engine's 12 h `PENDING_ORPHAN_AGE`. At 50 MB/s to two copies this is ~350 GB.
pub(crate) const MAX_MOVE: Duration = Duration::from_secs(4 * 3600);
/// How much of it the reads are at idle disk priority: enough for any object on a disk with time to
/// spare. The rest is for one without, so that a large object still gets there.
const IDLE_FOR: Duration = Duration::from_secs(3600);
/// Objects read from the move queue per index read.
const BATCH: usize = 64;

/// Where a project's move queue is resumed: the last object a pass got to.
pub(crate) type Cursor = (String, String);

/// How much one pass over a project may do before it yields to the next project. Checked
/// between objects: an object already moving finishes (within [`MAX_MOVE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PassLimits {
    pub(crate) objects: u64,
    /// Plaintext bytes of the objects tried, moved or not.
    pub(crate) bytes: u64,
    pub(crate) wall: Duration,
}

impl Default for PassLimits {
    fn default() -> Self {
        Self {
            objects: 1_000,
            bytes: 8 << 30,
            wall: Duration::from_secs(10 * 60),
        }
    }
}

/// The mover's place in each project's queue, and the order of its rounds. Each round gives
/// every project one bounded pass, starting one project later than the round before, so no
/// project is always first or always last.
#[derive(Debug, Default)]
pub(crate) struct Rotation {
    cursors: std::collections::HashMap<String, Cursor>,
    rounds: usize,
}

impl Rotation {
    /// This round's order over `projects` (the authoritative list): sorted, then rotated by
    /// the round number. Cursors of projects no longer listed are dropped.
    pub(crate) fn round(&mut self, mut projects: Vec<String>) -> Vec<String> {
        projects.sort_unstable();
        projects.dedup();
        self.cursors
            .retain(|p, _| projects.binary_search(p).is_ok());
        if !projects.is_empty() {
            let n = self.rounds % projects.len();
            projects.rotate_left(n);
        }
        self.rounds = self.rounds.wrapping_add(1);
        projects
    }

    /// Where `project_id`'s next pass starts (`None`: the front of its queue).
    pub(crate) fn cursor(&self, project_id: &str) -> Option<&Cursor> {
        self.cursors.get(project_id)
    }

    /// Keep where `project_id`'s next pass starts ([`MoveReport::resume`]).
    pub(crate) fn record(&mut self, project_id: &str, report: &MoveReport) {
        match &report.resume {
            Some(c) => {
                self.cursors.insert(project_id.to_string(), c.clone());
            }
            None => {
                self.cursors.remove(project_id);
            }
        }
    }
}

/// What a mover pass needs besides the project's store.
#[derive(Clone, Copy)]
pub(crate) struct MoverCtx<'a> {
    pub(crate) control: &'a Store,
    /// The SAME gates the control plane's delete drains.
    pub(crate) gates: &'a ProjectWriteGates,
    pub(crate) targets: &'a SlowTargets,
    pub(crate) stats: &'a SlowStats,
    pub(crate) limits: PassLimits,
    /// Cancelled when the server shuts down.
    pub(crate) stop: &'a CancellationToken,
}

/// Why a pass moved nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// No backup keys on this host (`AppState.backup_keys` is `None`).
    NoKeys,
    /// A delete holds or waits for the project's gate.
    Deleting,
    /// The project isn't registered.
    Gone,
    /// The project's data key is missing (now minted) or not yet confirmed off-host.
    KeyNotConfirmed,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MoveReport {
    pub(crate) skipped: Option<Skipped>,
    /// Objects swapped onto their remote copies, and their bytes.
    pub(crate) moved: u64,
    pub(crate) moved_bytes: u64,
    /// Objects a customer changed during their move.
    pub(crate) changed: u64,
    /// Objects whose move failed (left queued for the next pass).
    pub(crate) failed: u64,
    /// The pass stopped early: a delete began draining the project, or the server is
    /// stopping.
    pub(crate) interrupted: bool,
    /// Where the next pass starts: just after this object, or at the front of the queue when
    /// `None` (this pass reached the end, or stopped at a bound before passing the front).
    pub(crate) resume: Option<Cursor>,
}

/// One pass over `project_id`'s move queue, from just after `from` (`None`: its front),
/// bounded by `ctx.limits`. `store` must be the project's current root (the service's cached
/// entry); `keys` `None` moves nothing.
pub(crate) async fn move_project(
    ctx: MoverCtx<'_>,
    store: &ObjectStore,
    project_id: &str,
    keys: Option<MoverKeys<'_>>,
    from: Option<&Cursor>,
) -> Result<MoveReport> {
    let skipped = |s| {
        Ok(MoveReport {
            skipped: Some(s),
            resume: from.cloned(),
            ..Default::default()
        })
    };
    let Some(keys) = keys else {
        return skipped(Skipped::NoKeys);
    };
    let Some(gate) = ctx.gates.try_enter(project_id) else {
        return skipped(Skipped::Deleting);
    };
    let Some(generation) = ctx.control.project_generation(project_id)? else {
        return skipped(Skipped::Gone);
    };
    let Some(data_key) = keys::sealing_key(ctx.control, project_id, &generation, keys)? else {
        return skipped(Skipped::KeyNotConfirmed);
    };
    let started = Instant::now();
    let (mut tried, mut tried_bytes) = (0u64, 0u64);
    let mut report = MoveReport::default();
    let mut cursor: Option<Cursor> = from.cloned();
    // A pass that started mid-queue wraps to the front once, and stops where it started.
    let mut wrapped = false;
    'pass: loop {
        let after = cursor.as_ref().map(|(b, k)| (b.as_str(), k.as_str()));
        let jobs = store.next_to_move(after, BATCH).await?;
        if jobs.is_empty() {
            cursor = None;
            if from.is_some() && !wrapped {
                wrapped = true;
                continue;
            }
            break;
        }
        for job in &jobs {
            if wrapped && from.is_some_and(|(b, k)| (&job.bucket, &job.key) > (b, k)) {
                cursor = None;
                break 'pass;
            }
            if tried >= ctx.limits.objects
                || tried_bytes >= ctx.limits.bytes
                || started.elapsed() >= ctx.limits.wall
            {
                break 'pass;
            }
            if ctx.stop.is_cancelled() {
                report.interrupted = true;
                break 'pass;
            }
            let outcome = tokio::select! {
                biased;
                // A delete is waiting: let go now. A move cut off here leaves pending rows,
                // which the delete's handover queues for deletion with everything else.
                _ = gate.draining() => {
                    report.interrupted = true;
                    report.resume = cursor;
                    return Ok(report);
                }
                o = move_object(ctx, store, &data_key, job) => o,
            };
            if ctx.stop.is_cancelled() {
                // Given up for the shutdown, not failed: the next boot's pass retries it.
                report.interrupted = true;
                report.resume = cursor;
                return Ok(report);
            }
            tried += 1;
            tried_bytes = tried_bytes.saturating_add(job.segments.iter().map(|s| s.size).sum());
            cursor = Some((job.bucket.clone(), job.key.clone()));
            tally(ctx.stats, &mut report, project_id, job, outcome);
        }
    }
    report.resume = cursor;
    if report.moved + report.failed > 0 {
        info!(project = %project_id, moved = report.moved, bytes = report.moved_bytes,
            changed = report.changed, failed = report.failed,
            "slow tier: mover pass");
    }
    Ok(report)
}

fn tally(
    stats: &SlowStats,
    report: &mut MoveReport,
    project_id: &str,
    job: &MoveJob,
    outcome: Result<SwapOutcome>,
) {
    match outcome {
        Ok(SwapOutcome::Swapped) => {
            let bytes: u64 = job.segments.iter().map(|s| s.size).sum();
            report.moved += 1;
            report.moved_bytes += bytes;
            SlowStats::add(&stats.moved_objects, 1);
            SlowStats::add(&stats.moved_bytes, bytes);
        }
        Ok(SwapOutcome::Changed) => {
            report.changed += 1;
            SlowStats::add(&stats.moves_changed, 1);
        }
        Err(e) => {
            report.failed += 1;
            SlowStats::add(&stats.move_failures, 1);
            warn!(project = %project_id, bucket = %job.bucket, error = %format!("{e:#}"),
                "slow tier: move failed; its copies are garbage and the object stays queued");
        }
    }
}

/// Move one object: every segment to every target, then the swap. On anything but a swap,
/// every pending row this move made becomes garbage (a refused swap already did that).
async fn move_object(
    ctx: MoverCtx<'_>,
    store: &ObjectStore,
    data_key: &DataKey,
    job: &MoveJob,
) -> Result<SwapOutcome> {
    let mut pending: Vec<String> = Vec::with_capacity(job.segments.len());
    let idle_until = Instant::now() + IDLE_FOR;
    let attempt = async {
        let mut refs = Vec::with_capacity(job.segments.len());
        for seg in &job.segments {
            refs.push(copy_segment(ctx, store, data_key, seg, idle_until, &mut pending).await?);
        }
        let expected: Vec<String> = job.segments.iter().map(|s| s.id.clone()).collect();
        Ok::<_, anyhow::Error>(
            store
                .swap_to_remote(&job.bucket, &job.key, &expected, &refs)
                .await?,
        )
    };
    let result = tokio::select! {
        biased;
        () = ctx.stop.cancelled() => Err(anyhow!("the server is stopping")),
        r = tokio::time::timeout(MAX_MOVE, attempt) => match r {
            Ok(r) => r,
            Err(_) => Err(anyhow!("move did not finish within {MAX_MOVE:?}")),
        },
    };
    if !matches!(result, Ok(SwapOutcome::Swapped)) {
        for id in &pending {
            if let Err(e) = store.discard_remote_pending(id).await {
                // Left pending: the sweep makes it garbage once it is old enough.
                warn!(segment = %id, error = %e, "slow tier: pending copy not discarded");
            }
        }
    }
    result
}

/// Copy one local segment to every target; returns its remote [`SegRef`]. The pending row's id
/// is pushed to `pending` as soon as it exists, so the caller discards it whatever happens next.
async fn copy_segment(
    ctx: MoverCtx<'_>,
    store: &ObjectStore,
    data_key: &DataKey,
    seg: &SegRef,
    idle_until: Instant,
    pending: &mut Vec<String>,
) -> Result<SegRef> {
    let sealed_len = jkbase_seal::sealed_len(seg.size)?;
    let ids: Vec<ObjectId> = ctx
        .targets
        .targets()
        .iter()
        .map(|_| ObjectId::random())
        .collect();
    let mut copies: Vec<RemoteCopy> = ctx
        .targets
        .targets()
        .iter()
        .zip(&ids)
        .map(|(t, oid)| RemoteCopy {
            target: t.name.clone(),
            object_id: oid.to_hex(),
            version_id: String::new(),
            sealed_len,
        })
        .collect();
    let id = new_segment_id();
    store.add_remote_pending(&id, seg.size, &copies).await?;
    pending.push(id.clone());
    for ((target, oid), copy) in ctx.targets.targets().iter().zip(&ids).zip(&mut copies) {
        let key = remote_key(&copy.object_id).context("minted object id")?;
        let src = store.move_source(seg).await?;
        let sealed = seal_stream(
            src,
            data_key.object_key(oid),
            *oid,
            seg.size,
            ctx.targets.work_dir(),
            idle_until,
        )
        .await?;
        if sealed.info.sealed_len != sealed_len {
            bail!(
                "sealed {} bytes, expected {sealed_len}",
                sealed.info.sealed_len
            );
        }
        let put = target
            .client
            .put_file(&key, sealed.path(), StorageClass::InfrequentAccess)
            .await
            .with_context(|| format!("upload to {}", target.name))?;
        if put.size != sealed_len {
            bail!(
                "{} stored {} bytes, expected {sealed_len}",
                target.name,
                put.size
            );
        }
        copy.version_id = put.version_id;
    }
    if !store.record_remote_versions(&id, &copies).await? {
        bail!("pending segment {id} was swept as abandoned before its swap");
    }
    Ok(SegRef {
        id,
        size: seg.size,
        remote: Some(RemotePlacement {
            copies,
            written: now_secs(),
        }),
    })
}
