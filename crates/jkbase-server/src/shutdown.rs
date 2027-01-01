//! Process shutdown. An UPGRADE restart (fresh `.upgrading` flag) drains HTTP and leaves tenant
//! VMs running for the successor to re-adopt; a real shutdown hibernates every running VM it can
//! within systemd's stop timeout and leaves the rest running for re-adoption.

use crate::hibernate::{Why, hibernate_project};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_lock::lock_vm;
use crate::{build_reaper, l4_runtime, sleeps};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

/// How recently the `.upgrading` flag must have been written for `shutdown_signal` to treat a
/// SIGTERM as an UPGRADE (skip the drain, leave VMs for re-adoption) rather than a real
/// shutdown. A stale flag (deploy crashed after touching it but before `systemctl restart`)
/// falls back to draining — so a later operator `stop` never silently leaks running tenants.
pub(crate) const UPGRADE_FLAG_FRESHNESS_SECS: u64 = 300;

/// Hard ceiling (seconds) on the upgrade-restart HTTP drain (zero-bounce Phase 2) and on the end of the
/// disk copies. The process is GUARANTEED to `process::exit(0)` within this window of the SIGTERM, plus
/// `LEAVE_WAIT` (3 s) if a VM's disk is being moved just then — event-driven (it exits the
/// instant the proxy + storage in-flight work empties), so an idle box pays ~0. Well under
/// `TimeoutStopSec=120`, and small so a slow/hostile in-flight request can't widen the successor's
/// start delay. Bulk transfers exceeding it are cut at exit (no worse than today). See
/// `docs/zero-bounce-phase2-design.md`.
pub(crate) const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// No storage index is made ready for the successor after this much of an upgrade restart
/// ([`ready_indexes`]): enough before [`DRAIN_GRACE`] to say how it went.
const INDEXES_READY_BY: Duration = Duration::from_millis(4500);

/// Path of the upgrade-in-progress flag `deploy-server.sh` writes immediately before
/// `systemctl restart`. Its first line is the epoch second it was written (a second optional
/// line carries the deploy pid, for diagnostics only).
pub(crate) fn upgrade_flag_path(data_dir: &Path) -> PathBuf {
    data_dir.join(".upgrading")
}

/// True iff a FRESH upgrade flag is present (written < [`UPGRADE_FLAG_FRESHNESS_SECS`] ago).
pub(crate) fn upgrade_in_progress(data_dir: &Path) -> bool {
    let Ok(body) = std::fs::read_to_string(upgrade_flag_path(data_dir)) else {
        return false;
    };
    let Some(ts) = body
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u64>().ok())
    else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_sub(ts) < UPGRADE_FLAG_FRESHNESS_SECS
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn shutdown_signal(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    proxy_shutdown: tokio_util::sync::CancellationToken,
    storage_shutdown: tokio_util::sync::CancellationToken,
    auth_shutdown: tokio_util::sync::CancellationToken,
    upgrade_kind: Arc<std::sync::atomic::AtomicBool>,
    indexes_ready: tokio_util::sync::CancellationToken,
    l4_registry: l4_runtime::L4PortRegistry,
) {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to register SIGTERM handler");

    tokio::select! {
        _ = ctrl_c => {},
        _ = sigterm.recv() => {},
    }
    // The stop budget runs from the SIGTERM — systemd's TimeoutStopSec does — not from whenever
    // the hibernation pass gets the platform lock.
    let sigterm_at = tokio::time::Instant::now();

    // VM re-adoption §8: an UPGRADE restart (a fresh .upgrading flag) leaves tenant VMs RUNNING for
    // the next process to re-adopt — the zero-bounce goal. Phase 2 ALSO keeps the data plane up:
    // the systemd-owned :80/:443 sockets stay open (new connections queue for the successor) while
    // this process GRACEFULLY DRAINS in-flight HTTP. We must still exit WITHOUT running VmInstance
    // destructors (Drop/kill_on_drop would SIGKILL every survivor); the survivors live in
    // cgroups of their own, untouched by KillMode=mixed. A real shutdown (no fresh flag) falls
    // through and drains/hibernates as before.
    let data_dir = { platform.lock().await.data_dir.clone() };
    let upgrade = upgrade_in_progress(&data_dir);
    if upgrade {
        // Before anything that takes time: it has only what is left of DRAIN_GRACE.
        let by = (sigterm_at + INDEXES_READY_BY).into_std();
        ready_indexes(by, indexes_ready, jkbase_objectstore::ready_open_indexes);
    }
    // Who is falling asleep gets up first: up, a VM survives the restart, or gets its turn in the
    // pass below. Its half-made snapshot is worth nothing to the next process.
    sleeps::end_all(&platform).await;
    if upgrade {
        let n = platform.lock().await.vms.len();
        info!(
            running_vms = n,
            "upgrade restart (.upgrading present) — draining HTTP (proxy+storage+api), leaving \
             tenant VMs running for re-adoption"
        );
        // Stop accepting + begin draining the proxy + storage. The api drains via axum's own
        // graceful shutdown once we RETURN (NOT process::exit inline — that would skip the api
        // drain). Draining touches only connection-level state, never a VmInstance (the proxy's
        // SharedState is disjoint from PlatformState.vms), so no survivor is dropped.
        // Hand our L4 flow identities to the successor BEFORE draining, so a slow drain or the
        // DRAIN_GRACE watchdog can never exit past it. Only on THIS branch: a real shutdown
        // hibernates the VMs, so there is no surviving agent to resume against and a hand-off
        // would be a lie. Best-effort — a failure costs tuple continuity for one upgrade, never
        // correctness.
        // Best-effort AND panic-proof: this runs upstream of `upgrade_kind`, the drain and the
        // DRAIN_GRACE watchdog, so an unwind here would escape into `main`, run `PlatformState`'s
        // destructors and SIGKILL every survivor. Catch it and carry on with the upgrade.
        use futures_util::FutureExt as _;
        if std::panic::AssertUnwindSafe(l4_runtime::snapshot_handover(&l4_registry, &data_dir))
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::error!("l4 handover: snapshot panicked — continuing the upgrade without it");
        }
        proxy_shutdown.cancel();
        storage_shutdown.cancel();
        auth_shutdown.cancel();
        upgrade_kind.store(true, std::sync::atomic::Ordering::SeqCst);
        // Watchdog (adversarial BLOCKER-1): GUARANTEE the process exits within DRAIN_GRACE of the
        // SIGTERM no matter what any drain is doing — axum's graceful shutdown has NO internal
        // timeout, so a hostile tenant holding an authenticated `api.` request open could otherwise
        // stall to TimeoutStopSec (a LONGER gap than Phase 1). exit(0) skips destructors, sparing
        // the runtime VMs.
        tokio::spawn(async move {
            tokio::time::sleep_until(sigterm_at + DRAIN_GRACE).await;
            tracing::warn!("upgrade drain grace elapsed — exiting (cutting any remaining streams)");
            crate::disk_moves::no_more_pauses().await;
            std::process::exit(0);
        });
        crate::disk_leave::end_copies(&platform).await;
        crate::disk_moves::no_more_pauses().await;
        return;
    }

    // Normal shutdown: the VMs hibernate, so no agent survives to resume against. Drop any
    // hand-off rather than leaving the client 5-tuples of every live session on disk. (A VM the
    // pass runs out of time for is re-adopted without its L4 flow identities: it keeps serving, at
    // the cost of tuple continuity.)
    l4_runtime::handover::discard(&data_dir);
    // Kill the build VMs running at the SIGTERM first: their memory + I/O go to the snapshots, and
    // the out-of-time exit below skips the jailer's kill_on_drop, which otherwise ends them on a
    // stop. Runtime VMs are untouched. A build admitted DURING the pass is ended by that destructor
    // on the normal return, but outlives an out-of-time exit until the next start's reaper — as
    // every build did when systemd SIGKILLed the stop. Inside the budget: the bounds count from
    // the SIGTERM.
    let reaped = build_reaper::reap_orphan_builds(&build_reaper::ReapPaths::host(
        Path::new("/sys/fs/cgroup"),
        "jkbase-build",
        &data_dir.join("bj"),
    ))
    .await;
    info!(
        ?reaped,
        "shutdown signal received, build VMs killed; hibernating running VMs..."
    );

    // Before the VMs sleep: a copy would outlive them.
    crate::disk_leave::end_copies(&platform).await;
    let (n, outcome) = hibernation_pass(platform, routing, shipper, sigterm_at).await;

    if outcome.left_running.is_empty() && outcome.unsettled == 0 {
        // Return: axum drains the api and `main` returns, running the destructors (build VMs die
        // with their tasks).
        info!(vms = n, "all VMs hibernated, shutdown complete");
        return;
    }
    // Out of time, or a VM was busy. The VMs never started keep their hand-off records and run on in
    // cgroups of their own (KillMode=mixed spares it), so the next start re-adopts them as after
    // an upgrade; a host going down takes them with it, as systemd's SIGKILL would have. A hibernation
    // still in flight has already dropped its hand-off record (hibernate.rs R4), so the next start
    // reaps its paused FC and it cold-boots: no snapshot meta was published, so nothing
    // half-written is ever restored. A wake, deploy or delete that has a VM ends as in a crash
    // ([`crate::vm_ops`]). Exit WITHOUT destructors: returning would drop PlatformState, and
    // VmInstance's kill_on_drop would SIGKILL the very VMs left for re-adoption.
    tracing::warn!(
        left_running = ?outcome.left_running,
        unsettled = outcome.unsettled,
        "shutdown hibernation out of time or a VM busy; leaving the rest running for re-adoption"
    );
    for id in &outcome.left_running {
        tracing::warn!(project = %id, "VM left running by the stop");
    }
    // One of those may be on its way off a copy's live device: not left paused in the middle of it.
    crate::disk_moves::no_more_pauses().await;
    std::process::exit(0);
}

/// The successor reads every storage index left open by `exit(0)` from end to end, for minutes if it
/// is large, unless this process prepares it. Beside the drain, on a thread of its own: a panic
/// there ends that thread, where an unwind into `main` would kill the tenants' VMs. `done` is
/// cancelled when it ends, however it does.
fn ready_indexes(
    by: std::time::Instant,
    done: tokio_util::sync::CancellationToken,
    make_ready: fn(std::time::Instant) -> jkbase_objectstore::Readied,
) {
    let done = done.drop_guard();
    let spawned = sleeps::off_runtime(move || {
        let _done = done;
        let began = std::time::Instant::now();
        let got = make_ready(by);
        let took_ms = began.elapsed().as_millis() as u64;
        info!(
            ready = got.ready,
            left = got.left,
            took_ms,
            "storage indexes made ready for the restart; those left are repaired when next opened"
        );
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "no storage index made ready for the restart");
    }
}

/// Hibernate every running VM, within the stop's budget from `sigterm_at`. Returns how many there were.
async fn hibernation_pass(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    sigterm_at: tokio::time::Instant,
) -> (usize, ShutdownOutcome) {
    let running_projects: Vec<String> = {
        let mut plat = platform.lock().await;
        // A visitor queued behind a hibernation would wake the VM again, on the snapshot just written.
        plat.closing = true;
        to_hibernate(&plat.vm_states, |id| plat.vm_locks.try_lock(id).is_none())
    };
    let n = running_projects.len();
    let outcome = bounded_shutdown(
        sigterm_at,
        running_projects,
        SHUTDOWN_HIBERNATE_CONCURRENCY,
        SHUTDOWN_LAUNCH_WINDOW,
        SHUTDOWN_HARD_DEADLINE,
        move |id| {
            let (platform, routing, shipper) = (platform.clone(), routing.clone(), shipper.clone());
            async move {
                // The wait ends with the launch window: a hibernation begun later may not settle.
                let window = sigterm_at + SHUTDOWN_LAUNCH_WINDOW;
                let left = window.saturating_duration_since(tokio::time::Instant::now());
                let wait = SHUTDOWN_LOCK_WAIT.min(left);
                let Some(vm) = lock_vm(&platform, &id, wait).await else {
                    tracing::warn!(project = %id, "busy at shutdown, not hibernated");
                    return false;
                };
                info!(project = %id, "hibernating for shutdown");
                hibernate_project(&vm, &platform, &routing, &shipper, Why::MustStop).await;
                true
            }
        },
    )
    .await;
    (n, outcome)
}

/// How long the pass waits for a VM that another operation has. It keeps one of the few slots
/// meanwhile, and a deploy may take longer than the whole stop.
const SHUTDOWN_LOCK_WAIT: Duration = Duration::from_secs(10);

/// The VMs to hibernate, in the order they are seen to. Those a wake has at work are waited for like
/// any that is busy, then hibernated.
fn to_hibernate(states: &HashMap<String, VmLifecycle>, busy: impl Fn(&str) -> bool) -> Vec<String> {
    let running = states
        .iter()
        .filter(|(_, s)| matches!(s, VmLifecycle::Running | VmLifecycle::Waking));
    let mut ids: Vec<String> = running.map(|(id, _)| id.clone()).collect();
    // The busy ones last: each keeps a slot while it is waited for.
    ids.sort_by_cached_key(|id| (crate::mail_vm::goes_last(id), busy(id)));
    ids
}

/// Hibernations run at once during a real shutdown. Serial hibernation of a busy host overran
/// `TimeoutStopSec` (2026-12-10: SIGKILLed mid-snapshot), and snapshot I/O, not CPU, is the cost.
pub(crate) const SHUTDOWN_HIBERNATE_CONCURRENCY: usize = 4;
/// No hibernation STARTS after this much of the stop. A started one needs ~65 s at worst on its own
/// (2 s health probe + 3 s log flush + the 60 s snapshot bound in `hibernate_project`), plus any
/// wait for the platform lock and the force-stop arm's cleanup; the ~5 s left before
/// [`SHUTDOWN_HARD_DEADLINE`] absorbs that, and the deadline bounds it whatever happens.
/// A mail VM, the last to go, may need minutes more if its disk hangs (its death and its pages are
/// each waited for): then the deadline ends the pass, and it starts from cold.
pub(crate) const SHUTDOWN_LAUNCH_WINDOW: Duration = Duration::from_secs(40);
/// The whole shutdown hibernation pass ends by here — under the units' `TimeoutStopSec=120`
/// (tools/provision.sh, tools/deploy-server.sh), so this process exits on its own terms rather
/// than being SIGKILLed mid-snapshot.
pub(crate) const SHUTDOWN_HARD_DEADLINE: Duration = Duration::from_secs(110);

/// What a bounded shutdown pass left behind.
#[derive(Debug, Default)]
pub(crate) struct ShutdownOutcome {
    /// Never started: the launch window had closed (still running, hand-off intact), or another
    /// operation had the VM.
    pub(crate) left_running: Vec<String>,
    /// Started but not finished by the hard deadline.
    pub(crate) unsettled: usize,
}

/// Run `hibernate` over `ids`, at most `concurrency` at a time, starting none after
/// `launch_window` and waiting for none past `hard_deadline` (both from `start`, the SIGTERM).
/// `hibernate` returns false for a VM it had to leave running.
pub(crate) async fn bounded_shutdown<F, Fut>(
    start: tokio::time::Instant,
    ids: Vec<String>,
    concurrency: usize,
    launch_window: Duration,
    hard_deadline: Duration,
    hibernate: F,
) -> ShutdownOutcome
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    let slots = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let mut running = tokio::task::JoinSet::new();
    let mut out = ShutdownOutcome::default();
    for id in ids {
        // Checked first: `timeout_at` polls its future before the deadline, so with a free slot
        // an acquire past the window would still succeed and start a hibernation too late to
        // settle — one that has already dropped its hand-off when the process exits.
        if tokio::time::Instant::now() >= start + launch_window {
            out.left_running.push(id);
            continue;
        }
        let slot =
            tokio::time::timeout_at(start + launch_window, slots.clone().acquire_owned()).await;
        let Ok(Ok(slot)) = slot else {
            out.left_running.push(id);
            continue;
        };
        let fut = hibernate(id.clone());
        running.spawn(async move {
            let settled = fut.await;
            drop(slot);
            (!settled).then_some(id)
        });
    }
    let drained = tokio::time::timeout_at(start + hard_deadline, async {
        while let Some(ended) = running.join_next().await {
            out.left_running.extend(ended.ok().flatten());
        }
    })
    .await;
    if drained.is_err() {
        out.unsettled = running.len();
        // Leave them be rather than abort them: an abort would run their destructors mid-snapshot
        // (SIGKILL the paused FC, half-run cleanup). The caller exits next, skipping all of it.
        running.detach_all();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_moves::LEAVE_WAIT;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("p{i}")).collect()
    }

    #[test]
    fn a_mail_vm_that_may_hang_takes_nobodys_turn() {
        let mut states: HashMap<_, _> = ids(9)
            .into_iter()
            .flat_map(|id| [format!("{id}.mail"), format!("{id}.db"), id])
            .map(|id| (id, VmLifecycle::Running))
            .collect();
        states.insert("asleep".into(), VmLifecycle::Hibernated);
        states.insert("late".into(), VmLifecycle::Waking);
        let busy = |id: &str| id.starts_with("p1") || id == "late";
        let order = to_hibernate(&states, busy);
        assert_eq!(order.len(), 28);
        assert!(order[..19].iter().all(|id| !id.ends_with(".mail")));
        // Within each part, those that another operation has come last.
        for part in [&order[..19], &order[19..]] {
            assert!(part.is_sorted_by_key(|id| busy(id)), "{part:?}");
        }
    }

    /// Fast hibernations all run, never more than `concurrency` at once, and settle the pass.
    #[tokio::test(start_paused = true)]
    async fn bounded_shutdown_runs_all_within_the_concurrency_cap() {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(StdMutex::new(Vec::new()));
        let (l, p, d) = (live.clone(), peak.clone(), done.clone());
        let out = bounded_shutdown(
            tokio::time::Instant::now(),
            ids(10),
            3,
            SHUTDOWN_LAUNCH_WINDOW,
            SHUTDOWN_HARD_DEADLINE,
            move |id| {
                let (l, p, d) = (l.clone(), p.clone(), d.clone());
                async move {
                    let now = l.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    l.fetch_sub(1, Ordering::SeqCst);
                    d.lock().unwrap().push(id);
                    true
                }
            },
        )
        .await;
        assert!(out.left_running.is_empty());
        assert_eq!(out.unsettled, 0);
        assert_eq!(done.lock().unwrap().len(), 10);
        assert_eq!(peak.load(Ordering::SeqCst), 3);
    }

    /// The 2026-12-10 shape: slow snapshots on a busy host. Nothing starts after the launch
    /// window (those VMs are left running, by id, for re-adoption), and the pass returns by the
    /// hard deadline even when started hibernations hang.
    #[tokio::test(start_paused = true)]
    async fn bounded_shutdown_stops_launching_and_returns_by_the_deadline() {
        let started = Arc::new(AtomicUsize::new(0));
        let s = started.clone();
        let t0 = tokio::time::Instant::now();
        // Each takes 30 s, except p4 which hangs forever.
        let out = bounded_shutdown(
            tokio::time::Instant::now(),
            ids(12),
            2,
            Duration::from_secs(40),
            Duration::from_secs(110),
            move |id| {
                s.fetch_add(1, Ordering::SeqCst);
                async move {
                    let secs = if id == "p4" { 10_000 } else { 30 };
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    true
                }
            },
        )
        .await;
        assert!(t0.elapsed() <= Duration::from_secs(110));
        // Slots free at 30 s (p0,p1 → p2,p3 start); the next free at 60 s, past the window.
        assert_eq!(started.load(Ordering::SeqCst), 4);
        assert_eq!(out.left_running, ids(12)[4..].to_vec());
        assert_eq!(
            out.unsettled, 0,
            "p2/p3 settle at 60 s, well inside the deadline"
        );

        // A started hibernation that outlives the hard deadline is reported, not awaited.
        let t0 = tokio::time::Instant::now();
        let out = bounded_shutdown(
            tokio::time::Instant::now(),
            ids(1),
            4,
            Duration::from_secs(40),
            Duration::from_secs(110),
            |_| async {
                tokio::time::sleep(Duration::from_secs(10_000)).await;
                true
            },
        )
        .await;
        assert_eq!(t0.elapsed(), Duration::from_secs(110));
        assert!(out.left_running.is_empty());
        assert_eq!(out.unsettled, 1);
    }

    /// A pass that only gets going after the window (e.g. the platform lock was held) starts
    /// nothing, even with every slot free.
    #[tokio::test(start_paused = true)]
    async fn bounded_shutdown_past_the_window_starts_nothing() {
        let sigterm_at = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(60)).await;
        let started = Arc::new(AtomicUsize::new(0));
        let s = started.clone();
        let out = bounded_shutdown(
            sigterm_at,
            ids(3),
            4,
            SHUTDOWN_LAUNCH_WINDOW,
            SHUTDOWN_HARD_DEADLINE,
            move |_| {
                s.fetch_add(1, Ordering::SeqCst);
                async { true }
            },
        )
        .await;
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(out.left_running, ids(3));
        assert_eq!(out.unsettled, 0);
    }

    /// The restart goes on whatever becomes of the indexes.
    #[tokio::test]
    async fn the_wait_for_the_indexes_ends_even_by_a_panic() {
        fn fine(_: std::time::Instant) -> jkbase_objectstore::Readied {
            Default::default()
        }
        fn panics(_: std::time::Instant) -> jkbase_objectstore::Readied {
            panic!("on purpose")
        }
        for make_ready in [fine, panics] {
            let done = tokio_util::sync::CancellationToken::new();
            ready_indexes(std::time::Instant::now(), done.clone(), make_ready);
            let ended = tokio::time::timeout(Duration::from_secs(20), done.cancelled());
            ended.await.expect("ended");
        }
        assert!(INDEXES_READY_BY < DRAIN_GRACE);
    }

    /// The constants keep their reason: a hibernation started at the edge of the window
    /// (~65 s worst case) settles by the deadline, and the deadline beats systemd's SIGKILL, with the
    /// wait for the last move of a disk after it.
    #[test]
    fn shutdown_budget_fits_the_stop_timeout() {
        assert!(SHUTDOWN_LAUNCH_WINDOW + Duration::from_secs(65) <= SHUTDOWN_HARD_DEADLINE);
        const { assert!(DRAIN_GRACE.as_secs() < SHUTDOWN_HARD_DEADLINE.as_secs()) };
        assert!(SHUTDOWN_HARD_DEADLINE + LEAVE_WAIT < Duration::from_secs(120));
    }
}

#[cfg(test)]
#[path = "shutdown_vm_tests.rs"]
mod vm_tests;
