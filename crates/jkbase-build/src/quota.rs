//! Build-minute metering of a build VM, the mid-fan-out circuit breaker, and the approach
//! warning.

use super::{BuildDeps, now};
use tracing::{debug, warn};

/// Meter a build VM that has exited, whatever its outcome: timed-out and crashed builds held
/// resources too (anti-mining, threat-model P1-4).
///
/// Billed on the VM's WALL time, NOT its CPU time. The cgroup runs at
/// `cpu.max = 400%` over `vcpu_count: 4`, so CPU-second billing charged up to 4
/// quota-seconds per wall-second — every parallel build (npm/Vite/cargo/go all
/// parallelize by default) paid a ~3.5x multiplier against a cap the CLI and the
/// quota API both call "build-MINUTES". The unit now means what it says.
///
/// Anti-mining is unweakened: a miner has to HOLD the VM for the compute it
/// steals, and wall-clock bills exactly that. The real containment is the per-build
/// wall ceiling (1800 s default, admin-set up to 3600 s), `cpu.max` throttling, and
/// `max_concurrent`. CPU-time billing never distinguished a miner from a legitimate
/// `cargo build --release` (both saturate 4 vCPUs) — it only taxed tenants for using the
/// cores we gave them. `wall` starts before drive staging + boot, so idle/sub-tick builds
/// still bill ≥1 s and cannot escape the meter.
pub(super) fn meter_build_vm(
    deps: &BuildDeps,
    project_id: &str,
    target: &str,
    run: &jkbase_orch::build_vm::BuildRun,
) {
    let build_secs = billable_build_secs(run.wall);
    if build_secs > 0 {
        let hour = (now() / 3600) * 3600;
        if let Err(e) = deps.store.add_build_usage(project_id, hour, build_secs) {
            warn!(project = %project_id, target, error = %e,
                  "failed to record build-minute usage");
        }
    }
    // CPU is no longer billed, but keep it observable: a build whose CPU-seconds far
    // exceed its wall time is a parallelism signal, and one with near-zero CPU over a
    // long wall is stalled (usually on the fetch phase).
    debug!(
        project = %project_id, target, build_secs,
        cpu_secs = run.cpu_usec.map(|u| u.div_ceil(1_000_000)).unwrap_or(0),
        "build VM metered"
    );
    warn_if_build_quota_low(deps, project_id, target);
}

/// Month-to-date build-seconds used vs the project's monthly cap, or `None` on a
/// store error (callers then proceed — fail-open mid-build is acceptable; the
/// intake 402 gate is the primary control).
pub(super) fn build_quota_state(deps: &BuildDeps, project_id: &str) -> Option<(u64, u64)> {
    let month_start = jkbase_control::store::month_start_epoch(now());
    let used = deps
        .store
        .sum_month_to_date(project_id, month_start)
        .ok()?
        .build_seconds;
    let cap = deps
        .store
        .get_quota(project_id)
        .ok()?
        .build_seconds_per_month;
    Some((used, cap))
}

/// Build-seconds billed for one build VM that ran for `wall`: every STARTED second, so a
/// sub-second build bills 1 s and none can escape the meter. Truncating (`as_secs`) billed a
/// fast build 0 s and shaved up to a second off every other one.
pub(super) fn billable_build_secs(wall: std::time::Duration) -> u64 {
    wall.as_nanos().div_ceil(1_000_000_000) as u64
}

/// Fraction of the monthly cap at which a project is warned it is approaching the
/// build-minute wall. A tenant blocked mid-sprint with no prior signal has no way to
/// ask for a raise in time; this puts the approach in the operator's log.
const BUILD_QUOTA_WARN_FRACTION: u64 = 80;

/// Slack above the monthly cap that an ALREADY-RUNNING build may consume before the
/// mid-fan-out breaker stops it (see [`super::vm_build::build_one_target_inner`]).
///
/// A deploy that passed the intake gate should finish: cutting it off mid-fan-out
/// bills the tenant for the targets that already built and then activates nothing, so
/// they pay for a deploy they never received. The overdraft lets the in-flight deploy
/// land and leaves the *next* one to the intake 402. It is bounded so it can't be
/// farmed: `MAX_TARGETS` is 64, so without a ceiling one crafted manifest could ride a
/// single overrun into 64 x the build timeout of compute (1800 s by default, up to 3600 s
/// where an admin raised it).
///
/// The breaker is checked only before a target starts, so the true overrun is this
/// overdraft plus whatever the targets already running then go on to use — each up to its
/// timeout. For a project an admin granted a longer timeout, that tail is up to 3600 s per
/// in-flight target, not the default 1800 s: the grant is the operator accepting that.
pub(super) const BUILD_QUOTA_OVERDRAFT_SECS: u64 = 1800;

/// Whether an in-flight fan-out must stop: month-to-date use has exhausted the cap
/// AND the overdraft that lets an admitted deploy finish. Pure so the threshold is
/// unit-testable without a store.
pub(super) fn build_quota_tripped(used: u64, cap: u64) -> bool {
    used >= cap.saturating_add(BUILD_QUOTA_OVERDRAFT_SECS)
}

/// Whether a project has crossed [`BUILD_QUOTA_WARN_FRACTION`] of its cap. A zero cap
/// (build disabled) never warns — the intake gate refuses it outright. Pure so the
/// threshold is unit-testable without a store.
pub(super) fn build_quota_low(used: u64, cap: u64) -> bool {
    cap > 0 && used.saturating_mul(100) >= cap.saturating_mul(BUILD_QUOTA_WARN_FRACTION)
}

/// Log when a project crosses [`BUILD_QUOTA_WARN_FRACTION`] of its monthly build cap.
/// Best-effort and non-blocking: a store error just means no warning.
pub(super) fn warn_if_build_quota_low(deps: &BuildDeps, project_id: &str, target: &str) {
    let Some((used, cap)) = build_quota_state(deps, project_id) else {
        return;
    };
    if !build_quota_low(used, cap) {
        return;
    }
    warn!(
        project = %project_id, target = %target, used, cap,
        pct = used.saturating_mul(100) / cap,
        "project approaching its monthly build-minute cap"
    );
}
