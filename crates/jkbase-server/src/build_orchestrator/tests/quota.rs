//! Mid-fan-out build-minute breaker + the approach warning.

use super::*;

#[test]
fn quota_breaker_lets_an_admitted_build_finish_then_stops_it() {
    let cap = 12_000; // the 200-build-minute platform default
    // Admitted at the cap, the fan-out continues into the overdraft: the deploy the
    // intake gate let in is not billed for targets it then refuses to activate.
    assert!(!build_quota_tripped(cap, cap));
    assert!(!build_quota_tripped(cap + BUILD_QUOTA_OVERDRAFT_SECS - 1, cap));
    // Past the overdraft it stops, so one crafted MAX_TARGETS manifest can't ride a
    // single overrun into hours of compute.
    assert!(build_quota_tripped(cap + BUILD_QUOTA_OVERDRAFT_SECS, cap));
    // A zero cap can't underflow into a free pass.
    assert!(build_quota_tripped(u64::MAX, 0));
}

#[test]
fn quota_warning_fires_at_the_warn_fraction() {
    let cap = 12_000;
    assert!(!build_quota_low(9_599, cap)); // 79.9%
    assert!(build_quota_low(9_600, cap)); // 80.0%
    assert!(build_quota_low(cap, cap));
    // A zero cap never warns (the intake gate refuses it outright) and can't divide by zero.
    assert!(!build_quota_low(0, 0));
    assert!(!build_quota_low(50, 0));
    // Near-u64 usage saturates rather than wrapping into a false negative.
    assert!(build_quota_low(u64::MAX, cap));
}
