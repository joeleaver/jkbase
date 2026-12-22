//! The slow tier's background passes, on timers ([`Schedule`]): the mover, the release, the
//! drainer and the daily provider check. Started at boot only when the tier is configured.
//!
//! **Delete and shutdown stop them.** Every per-project step holds the project's write gate,
//! taken with `try_enter` (never waits, never enters while a delete drains or is queued), and
//! opens only a root that exists (`pass_store`), so a pass can't recreate a deleted root
//! (P0-DEL-1); the mover also stops mid-pass when a delete starts draining. Shutdown cancels
//! `stop`: no new pass starts, the move in flight gives up and discards its pending rows, a
//! release stops at its next swap boundary (freeing what it already checked), and a provider
//! check in progress is dropped (it commits nothing it hasn't finished deciding).
//!
//! **Keys.** Moving and releasing need the backup keys (`AppState.backup_keys`): without them
//! nothing is sealed or read back, so neither pass runs, and that is logged once. Draining
//! and the provider check need no key and run whenever the tier is on.

use jkbase_control::backup_keys::BackupKeys;
use jkbase_objectstore::ObjectStore;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::drainer::{drain_project, drain_queue};
use super::keys::{MoverKeys, reading_key};
use super::mover::{MoverCtx, PassLimits, Rotation, move_project};
use super::provider_check::{check, new_host_hold, restoring};
use super::release::{ReleaseCtx, ReleaseRetries, release_confirmed};
use super::{now_secs, stats::SlowStats};
use crate::boot::supervise::supervise_until;
use crate::objectstore_service::ObjectStoreService;

/// A mover round (one bounded pass per project, [`PassLimits`]) starts this long after the last
/// one ended: a fresh slow upload waits about this long to start moving.
pub(crate) const MOVE_EVERY: Duration = Duration::from_secs(60);
/// Release checks run this often: the first after a backup confirms a move is at most this
/// late, and each check reads every copy back (provider GETs), so not much more often.
pub(crate) const RELEASE_EVERY: Duration = Duration::from_secs(15 * 60);
/// Remote garbage is deleted this often: an overwritten copy is billed until then.
pub(crate) const DRAIN_EVERY: Duration = Duration::from_secs(10 * 60);
/// The provider check's first run, after boot settles (the sweep has migrated every store).
pub(crate) const CHECK_FIRST: Duration = Duration::from_secs(3600);
/// Then daily: it lists every copy and reads every index sixteen times.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);

/// The passes' timers. [`Default`] is the constants above; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Schedule {
    pub(crate) move_every: Duration,
    pub(crate) release_every: Duration,
    pub(crate) drain_every: Duration,
    pub(crate) check_first: Duration,
    pub(crate) check_every: Duration,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            move_every: MOVE_EVERY,
            release_every: RELEASE_EVERY,
            drain_every: DRAIN_EVERY,
            check_first: CHECK_FIRST,
            check_every: CHECK_EVERY,
        }
    }
}

/// Start the passes over `svc`'s slow tier, moving and releasing with `keys`
/// (`AppState.backup_keys`). `None` if the tier is off. The tasks end once `stop` is
/// cancelled; await the set to let a move in flight discard its rows.
///
/// **Supervised.** Each pass runs under [`supervise_until`]: one that panics or returns on its
/// own is logged at `error` and started again after a backoff, never left dead unnoticed, and
/// its [`LoopHealth`](crate::boot::supervise::LoopHealth) (running, restarts) is in
/// `GET /slow-tier/stats`.
pub(crate) fn spawn(
    svc: Arc<ObjectStoreService>,
    keys: Option<Arc<BackupKeys>>,
    schedule: Schedule,
    stop: CancellationToken,
) -> Option<JoinSet<()>> {
    let loops = &svc.slow_tier()?.stats.loops;
    let (mover, release, drain, check) = (
        loops.mover.clone(),
        loops.release.clone(),
        loops.drain.clone(),
        loops.check.clone(),
    );
    let mut set = JoinSet::new();
    match keys {
        Some(keys) => {
            let (s, k, st) = (svc.clone(), keys.clone(), stop.clone());
            set.spawn(supervise_until(
                "slow-tier mover",
                stop.clone(),
                mover,
                move || mover_loop(s.clone(), k.clone(), schedule.move_every, st.clone()),
            ));
            let (s, st) = (svc.clone(), stop.clone());
            set.spawn(supervise_until(
                "slow-tier release",
                stop.clone(),
                release,
                move || release_loop(s.clone(), keys.clone(), schedule.release_every, st.clone()),
            ));
        }
        None => warn!(
            "slow tier: no backup keys (--backup-config unset); nothing moves to the provider \
             and STANDARD_IA objects stay on local disk"
        ),
    }
    let (s, st) = (svc.clone(), stop.clone());
    set.spawn(supervise_until(
        "slow-tier drain",
        stop.clone(),
        drain,
        move || drain_loop(s.clone(), schedule.drain_every, st.clone()),
    ));
    let st = stop.clone();
    set.spawn(supervise_until("slow-tier check", stop, check, move || {
        check_loop(svc.clone(), schedule, st.clone())
    }));
    Some(set)
}

/// Wait `d`; `false` if the server stops first.
async fn wait(stop: &CancellationToken, d: Duration) -> bool {
    tokio::select! {
        () = stop.cancelled() => false,
        () = tokio::time::sleep(d) => true,
    }
}

/// Registered project ids, or none this round (logged).
fn projects(svc: &ObjectStoreService, pass: &str) -> Vec<String> {
    match svc.control().list_projects() {
        Ok(p) => p.into_iter().map(|p| p.id).collect(),
        Err(e) => {
            warn!(pass, error = %e, "slow tier: project list unreadable; pass skipped");
            Vec::new()
        }
    }
}

fn stats(svc: &ObjectStoreService) -> Option<(&super::config::SlowTargets, &SlowStats)> {
    svc.slow_tier().map(|t| (&*t.targets, &*t.stats))
}

async fn mover_loop(
    svc: Arc<ObjectStoreService>,
    keys: Arc<BackupKeys>,
    every: Duration,
    stop: CancellationToken,
) {
    let Some((targets, stats)) = stats(&svc) else {
        return;
    };
    let mut rotation = Rotation::default();
    while wait(&stop, every).await {
        for pid in rotation.round(projects(&svc, "move")) {
            if stop.is_cancelled() {
                return;
            }
            let Some(_gate) = svc.gates().try_enter(&pid) else {
                continue;
            };
            let store = match svc.pass_store(&pid).await {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(e) => {
                    warn!(project = %pid, error = %e, "slow tier: store unopenable; not moved");
                    continue;
                }
            };
            // Nothing queued: no pass, so no data key is minted for a project with nothing slow.
            match store.next_to_move(None, 1).await {
                Ok(q) if q.is_empty() => {
                    svc.close_store(store).await;
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    warn!(project = %pid, error = %e, "slow tier: move queue unreadable");
                    svc.close_store(store).await;
                    continue;
                }
            }
            let ctx = MoverCtx {
                control: svc.control(),
                gates: svc.gates(),
                targets,
                stats,
                limits: PassLimits::default(),
                stop: &stop,
            };
            let from = rotation.cursor(&pid).cloned();
            let keys = Some(MoverKeys::of(&keys));
            match move_project(ctx, &store, &pid, keys, from.as_ref()).await {
                Ok(r) => {
                    if r.moved + r.failed + r.changed > 0 {
                        info!(project = %pid, moved = r.moved, bytes = r.moved_bytes,
                            failed = r.failed, changed = r.changed, "slow tier: move pass");
                    } else if let Some(s) = &r.skipped {
                        debug!(project = %pid, skipped = ?s, "slow tier: move pass skipped");
                    }
                    rotation.record(&pid, &r);
                }
                Err(e) => warn!(project = %pid, error = %e, "slow tier: move pass failed"),
            }
            svc.close_store(store).await;
        }
    }
}

async fn release_loop(
    svc: Arc<ObjectStoreService>,
    keys: Arc<BackupKeys>,
    every: Duration,
    stop: CancellationToken,
) {
    let mut retries = Retries::new();
    while wait(&stop, every).await {
        let listed = projects(&svc, "release");
        retries.retain(|p, _| listed.contains(p));
        for pid in listed {
            if stop.is_cancelled() {
                return;
            }
            if let Err(e) = release_one(&svc, &keys, &pid, &mut retries, &stop).await {
                warn!(project = %pid, error = %e, "slow tier: release pass failed");
            }
        }
    }
}

/// A project's release backoff, for its current incarnation (swap numbers restart in a
/// recreated one).
type Retries = HashMap<String, (String, ReleaseRetries)>;

async fn release_one(
    svc: &ObjectStoreService,
    keys: &BackupKeys,
    pid: &str,
    retries: &mut Retries,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    let control = svc.control();
    let Some(_gate) = svc.gates().try_enter(pid) else {
        return Ok(());
    };
    // Read under the gate, with the generation: a delete can't run between these reads and
    // the release, so a project deleted and re-created under the same id is never released
    // against its old incarnation's confirmed sequence.
    let Some(generation) = control.project_generation(pid)? else {
        return Ok(());
    };
    // No confirmed index backup: nothing may be freed, and nothing is opened.
    let Some(confirmed) = control.confirmed_index_seq(pid)? else {
        return Ok(());
    };
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(());
    };
    let held = retries
        .entry(pid.to_string())
        .or_insert_with(|| (generation.clone(), ReleaseRetries::default()));
    if held.0 != generation {
        *held = (generation, ReleaseRetries::default());
    }
    let r = release_in(svc, keys, pid, &store, confirmed, &mut held.1, stop).await;
    svc.close_store(store).await;
    r
}

async fn release_in(
    svc: &ObjectStoreService,
    keys: &BackupKeys,
    pid: &str,
    store: &ObjectStore,
    confirmed: u64,
    retries: &mut ReleaseRetries,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    let Some((targets, stats)) = stats(svc) else {
        return Ok(());
    };
    if store.awaiting_release().await?.0 == 0 {
        return Ok(());
    }
    let key = reading_key(svc.control(), pid, &keys.host_key)?;
    let ctx = ReleaseCtx {
        targets,
        stats,
        key: &key,
        retries,
        now: now_secs(),
        stop,
    };
    let r = release_confirmed(store, ctx, Some(confirmed)).await?;
    if r.freed + r.restored + r.given_up > 0 {
        info!(project = %pid, freed = r.freed, restored = r.restored, held = r.held,
            given_up = r.given_up, "slow tier: release pass");
    }
    Ok(())
}

async fn drain_loop(svc: Arc<ObjectStoreService>, every: Duration, stop: CancellationToken) {
    let Some((targets, stats)) = stats(&svc) else {
        return;
    };
    while wait(&stop, every).await {
        for pid in projects(&svc, "drain") {
            if stop.is_cancelled() {
                return;
            }
            let Some(_gate) = svc.gates().try_enter(&pid) else {
                continue;
            };
            let store = match svc.pass_store(&pid).await {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(e) => {
                    warn!(project = %pid, error = %e, "slow tier: store unopenable; not drained");
                    continue;
                }
            };
            match drain_project(svc.control(), svc.gates(), targets, stats, &store, &pid).await {
                Ok(r) if r.deleted + r.left > 0 => {
                    info!(project = %pid, deleted = r.deleted, left = r.left, "slow tier: drained")
                }
                Ok(_) => {}
                Err(e) => warn!(project = %pid, error = %e, "slow tier: drain failed"),
            }
            svc.close_store(store).await;
        }
        // After the projects' own garbage, which no other index names.
        if new_host_hold(&svc.objectstore_dir()).unwrap_or(true) {
            info!("slow tier: files are still to be restored on this new host; delete queue held");
            continue;
        }
        match drain_queue(svc.control(), targets, stats).await {
            Ok(r) if r.deleted + r.left > 0 => {
                info!(
                    deleted = r.deleted,
                    left = r.left,
                    "slow tier: delete queue drained"
                )
            }
            Ok(_) => {}
            Err(e) => warn!(error = %e, "slow tier: delete queue drain failed"),
        }
    }
}

async fn check_loop(svc: Arc<ObjectStoreService>, schedule: Schedule, stop: CancellationToken) {
    let Some((targets, stats)) = stats(&svc) else {
        return;
    };
    let dir = svc.objectstore_dir();
    let mut next = schedule.check_first;
    while wait(&stop, next).await {
        next = schedule.check_every;
        if restoring(&dir).unwrap_or(true) {
            info!("slow tier: indexes are being restored; provider check skipped");
            continue;
        }
        let run = check(svc.control(), targets, stats, svc.as_ref(), &dir);
        let res = tokio::select! {
            () = stop.cancelled() => return,
            r = run => r,
        };
        match res {
            Ok(r) => info!(
                listed = r.listed,
                orphans = r.orphans_queued,
                young = r.orphans_young,
                foreign = r.foreign,
                missing = r.missing,
                restored = r.restored,
                "slow tier: provider check"
            ),
            Err(e) => warn!(error = %e, "slow tier: provider check failed"),
        }
    }
}
