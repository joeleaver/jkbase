//! What a build VM's end means for the build, before its exit status is read: a crash, a
//! timeout, or — for a two-phase Dockerfile build (design §4.4) — a fetch stage the network
//! window cut off. Messages name the phase, so the tenant knows which part of the Dockerfile to
//! change.
//!
//! The window verdict is the host's own: the seal it fired at `fetch_deadline` (not the
//! guest's fetch-complete) is the fact, so a two-phase build sealed by the deadline fails even
//! if the guest reports success. Nothing the guest writes can turn that into a pass.

use super::dockerfile::disk_budget_hint;
use jkbase_orch::build_vm::{BuildOutcome, SealCause};
use std::time::Duration;

/// Firecracker's RLIMIT_FSIZE is process-wide: a guest write past the scratch/output budget
/// SIGXFSZ-kills the VM (signal 25 on Linux).
const SIGXFSZ: i32 = 25;

/// What the host knows about a finished build VM.
pub(super) struct VmEnd<'a> {
    pub outcome: BuildOutcome,
    /// What sealed the network, if it was sealed.
    pub seal: Option<SealCause>,
    /// Two-phase mode's online stage; `None` for every other build.
    pub fetch_stage: Option<&'a str>,
    pub fetch_deadline: Duration,
    /// The project's total build timeout.
    pub timeout: Duration,
    pub is_dockerfile: bool,
    pub scratch_bytes: u64,
    pub output_bytes: u64,
}

/// The failure the VM's end establishes on its own, or `None` when the guest's exit status
/// decides. Pure.
pub(super) fn failure(end: &VmEnd<'_>) -> Option<String> {
    if let BuildOutcome::Crashed { code, signal } = end.outcome {
        // An actionable "ran out of build space" rather than a crash that reads like an OOM.
        if signal == Some(SIGXFSZ) {
            let gib = |b: u64| format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64);
            return Some(format!(
                "build exceeded its disk budget (scratch {} / output {}){}",
                gib(end.scratch_bytes),
                gib(end.output_bytes),
                disk_budget_hint(end.is_dockerfile)
            ));
        }
        return Some(format!(
            "build VM crashed (code={code:?}, signal={signal:?}) — likely cgroup OOM-kill or panic"
        ));
    }
    if let Some(stage) = end.fetch_stage
        && end.seal == Some(SealCause::Deadline)
    {
        return Some(format!(
            "fetch stage `{stage}` exceeded the {} s network window (phase 1, online); move \
             slow steps out of the fetch stage, or split them so a later deploy reuses what \
             finished",
            end.fetch_deadline.as_secs()
        ));
    }
    if end.outcome == BuildOutcome::TimedOut {
        let secs = end.timeout.as_secs();
        return Some(match end.fetch_stage {
            Some(stage) => format!(
                "phase 2 (offline, after the fetch stage `{stage}`) exceeded the project's {secs} s \
                 build timeout"
            ),
            None => format!("build timed out after {secs}s"),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(outcome: BuildOutcome, seal: Option<SealCause>, stage: Option<&str>) -> VmEnd<'_> {
        VmEnd {
            outcome,
            seal,
            fetch_stage: stage,
            fetch_deadline: Duration::from_secs(600),
            timeout: Duration::from_secs(3600),
            is_dockerfile: true,
            scratch_bytes: 8 << 30,
            output_bytes: 4 << 30,
        }
    }

    #[test]
    fn a_completed_run_is_judged_by_its_status() {
        for stage in [None, Some("deps")] {
            assert_eq!(
                failure(&end(
                    BuildOutcome::Completed,
                    Some(SealCause::Signalled),
                    stage
                )),
                None
            );
        }
        // Single-phase keeps today's behaviour: a deadline seal is not itself a failure.
        assert_eq!(
            failure(&end(
                BuildOutcome::Completed,
                Some(SealCause::Deadline),
                None
            )),
            None
        );
        assert_eq!(failure(&end(BuildOutcome::Completed, None, None)), None);
    }

    #[test]
    fn a_two_phase_build_sealed_by_the_deadline_fails_with_the_window() {
        let want = "fetch stage `deps` exceeded the 600 s network window (phase 1, online); \
                    move slow steps out of the fetch stage, or split them so a later deploy \
                    reuses what finished";
        // Even when the guest says it completed: the host's seal is the fact.
        for outcome in [BuildOutcome::Completed, BuildOutcome::TimedOut] {
            let got = failure(&end(outcome, Some(SealCause::Deadline), Some("deps")));
            assert_eq!(got.as_deref(), Some(want), "{outcome:?}");
        }
    }

    #[test]
    fn a_timeout_names_the_offline_phase_and_the_project_timeout() {
        let got = failure(&end(
            BuildOutcome::TimedOut,
            Some(SealCause::Signalled),
            Some("deps"),
        ));
        assert_eq!(
            got.as_deref(),
            Some(
                "phase 2 (offline, after the fetch stage `deps`) exceeded the project's 3600 s \
                 build timeout"
            )
        );
        let got = failure(&end(
            BuildOutcome::TimedOut,
            Some(SealCause::Signalled),
            None,
        ));
        assert_eq!(
            got.as_deref(),
            Some("build timed out after 3600s"),
            "the project's, not a default"
        );
    }

    #[test]
    fn crashes_win_and_a_disk_crash_says_so() {
        let xfsz = BuildOutcome::Crashed {
            code: None,
            signal: Some(SIGXFSZ),
        };
        let got = failure(&end(xfsz, Some(SealCause::Deadline), Some("deps"))).unwrap();
        assert!(
            got.starts_with("build exceeded its disk budget (scratch 8.0 GiB / output 4.0 GiB)"),
            "{got}"
        );
        let oom = BuildOutcome::Crashed {
            code: Some(1),
            signal: Some(9),
        };
        let got = failure(&end(oom, None, None)).unwrap();
        assert!(
            got.starts_with("build VM crashed (code=Some(1), signal=Some(9))"),
            "{got}"
        );
    }
}
