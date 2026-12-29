//! The host-wide build-memory budget every build VM, of every tenant, reserves from before it
//! boots (see `build_sizing` for why it exists: per-project VM sizes are only safe on a shared
//! host if their sum is bounded).
//!
//! Admission is `fair_admission`'s (max-min fair across tenants, with a pinned head); this is
//! its memory flavour: a fixed capacity, in MiB. The pinned head therefore waits at most until
//! the VMs already running exit: one build-VM lifetime. `max_wait` (twice the longest one, see
//! `build_sizing::budget_max_wait`) only expires for a waiter queued behind OTHER waiters, e.g.
//! its own tenant's backlog, and the error says which.

use std::time::Duration;

use anyhow::{Result, bail};

use crate::fair_admission::{Capacity, Denied, FairBudget};

/// One build VM's hold on the memory budget; dropping it returns the memory and admits whoever
/// is next.
pub type MemReservation = crate::fair_admission::Reservation;

/// Host-wide build-memory budget (MiB). Cheap to share behind an `Arc`.
#[derive(Debug)]
pub struct BuildMemBudget {
    total_mib: u32,
    budget: FairBudget,
}

impl BuildMemBudget {
    pub fn new(total_mib: u32, max_wait: Duration) -> Self {
        let total = u64::from(total_mib);
        Self {
            total_mib,
            // Memory is only ever freed by a release, so there is nothing to resample.
            budget: FairBudget::new(max_wait, Capacity::Fixed(total)),
        }
    }

    /// A budget no test build can exhaust (1 TiB, waits up to an hour), for harnesses that
    /// exercise everything but the budget itself.
    #[cfg(any(test, feature = "test-support"))]
    pub fn unlimited() -> Self {
        Self::new(1 << 20, Duration::from_secs(3600))
    }

    pub fn total_mib(&self) -> u32 {
        self.total_mib
    }

    /// Reserve `mib` for one build VM of `tenant`, waiting (up to `max_wait`) for its fair turn.
    /// A VM larger than the whole budget could never fit, so it's refused at once.
    pub async fn reserve(&self, tenant: &str, mib: u32) -> Result<MemReservation> {
        let total = self.total_mib;
        if mib > total {
            bail!(
                "build VM needs {mib} MiB but the host's whole build-memory budget is {total} MiB; \
                 the platform operator must lower this project's build memory"
            );
        }
        match self.budget.reserve(tenant, u64::from(mib)).await {
            Ok(r) => Ok(r),
            // A fixed capacity refuses nothing at dispatch; kept total for the type.
            Err(Denied::NeverFits) => bail!(
                "build VM needs {mib} MiB, more than the host's whole build-memory budget \
                 ({total} MiB); the platform operator must lower this project's build memory"
            ),
            Err(Denied::WaitedOut(out)) => {
                let secs = out.waited.as_secs();
                let own = out.own_held;
                if own > 0 {
                    bail!(
                        "this build VM ({mib} MiB) waited {secs}s for build memory behind this \
                         account's other running builds ({own} MiB); deploy fewer projects at \
                         once, or retry"
                    )
                }
                bail!(
                    "the host's build capacity stayed busy for {secs}s (this build VM needs \
                     {mib} MiB); retry the deploy"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SHORT: Duration = Duration::from_millis(50);

    async fn not_admitted(b: &BuildMemBudget, tenant: &str, mib: u32) -> bool {
        tokio::time::timeout(SHORT, b.reserve(tenant, mib))
            .await
            .is_err()
    }

    fn queued(b: &BuildMemBudget) -> usize {
        b.budget.queued()
    }

    #[tokio::test]
    async fn admits_what_fits_and_refuses_what_never_can() {
        let b = BuildMemBudget::new(8192, Duration::from_secs(5));
        let a = b.reserve("t1", 4096).await.unwrap();
        let c = b.reserve("t2", 4096).await.unwrap();
        assert!(not_admitted(&b, "t3", 1024).await, "budget exhausted");
        assert_eq!(queued(&b), 0, "a cancelled wait leaves the queue");
        drop(a);
        let d = b
            .reserve("t3", 4096)
            .await
            .expect("released memory is reusable");
        drop((c, d));
        assert_eq!(
            (b.budget.held(), b.budget.holders()),
            (0, 0),
            "all returned"
        );
        let err = b.reserve("t1", 8193).await.unwrap_err().to_string();
        assert!(
            err.contains("8193 MiB") && err.contains("8192 MiB"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn one_tenant_may_use_an_idle_host_whole() {
        let b = BuildMemBudget::new(8192, Duration::from_secs(5));
        let _x = b.reserve("solo", 4096).await.unwrap();
        let _y = b.reserve("solo", 4096).await.unwrap();
    }

    // The cross-tenant DoS the review found: tenants flooding the budget (any number of
    // targets, from two free accounts) must not keep a tenant with nothing running waiting
    // behind their backlog — it gets the very next freed memory, even though the releasing
    // tenant then holds nothing too (round-robin: it was served more recently).
    #[tokio::test]
    async fn a_tenant_with_nothing_running_goes_before_others_backlogs() {
        let b = Arc::new(BuildMemBudget::new(8192, Duration::from_secs(5)));
        let a1 = b.reserve("greedy-a", 4096).await.unwrap();
        let _b1 = b.reserve("greedy-b", 4096).await.unwrap();
        let mut backlog = Vec::new();
        for t in ["greedy-a", "greedy-b", "greedy-a", "greedy-b"] {
            let b = b.clone();
            backlog.push(tokio::spawn(async move { b.reserve(t, 4096).await }));
        }
        while queued(&b) < 4 {
            tokio::task::yield_now().await;
        }
        let victim = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("victim", 4096).await })
        };
        while queued(&b) < 5 {
            tokio::task::yield_now().await;
        }
        drop(a1);
        let v = tokio::time::timeout(Duration::from_secs(1), victim)
            .await
            .expect("the victim is admitted on the first release")
            .unwrap()
            .unwrap();
        assert_eq!(queued(&b), 4, "no greedy waiter went first");
        drop(v);
        for h in backlog {
            h.abort();
        }
    }

    #[tokio::test]
    async fn the_head_is_never_overtaken_so_big_vms_are_not_starved() {
        let b = Arc::new(BuildMemBudget::new(8192, Duration::from_secs(5)));
        let held = b.reserve("busy", 4096).await.unwrap();
        // `big` (holding nothing) is the fairest waiter but doesn't fit yet...
        let big = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("big", 6144).await })
        };
        while queued(&b) < 1 {
            tokio::task::yield_now().await;
        }
        // ...so a later small request that WOULD fit waits behind it.
        assert!(not_admitted(&b, "small", 1024).await);
        drop(held);
        let r = tokio::time::timeout(Duration::from_secs(1), big)
            .await
            .expect("the head is admitted once enough frees")
            .unwrap()
            .unwrap();
        drop(r);
    }

    // Review round 3: with the head re-chosen on every release, tenants cycling small builds
    // (each coming back idle, so "fairer" than the waiting big VM) overtook it forever.
    #[tokio::test]
    async fn a_pinned_head_is_not_overtaken_by_tenants_cycling_small_builds() {
        let b = Arc::new(BuildMemBudget::new(8192, Duration::from_secs(5)));
        let a = b.reserve("cycler-a", 4096).await.unwrap();
        let c = b.reserve("cycler-b", 4096).await.unwrap();
        let big = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("big", 8192).await })
        };
        while queued(&b) < 1 {
            tokio::task::yield_now().await;
        }
        // A's build exits; `big` still doesn't fit (B holds 4096), so it is pinned...
        drop(a);
        // ...and A, back idle and holding nothing, can't take the freed memory past it.
        assert!(not_admitted(&b, "cycler-a", 4096).await);
        drop(c);
        let r = tokio::time::timeout(Duration::from_secs(1), big)
            .await
            .expect("the pinned head is admitted once the running VMs exit")
            .unwrap()
            .unwrap();
        assert_eq!(queued(&b), 0);
        drop(r);
        b.reserve("cycler-a", 4096).await.expect("budget intact");
    }

    #[tokio::test]
    async fn waiting_is_bounded_and_says_whose_builds_were_in_the_way() {
        let b = BuildMemBudget::new(4096, SHORT);
        let held = b.reserve("t1", 4096).await.unwrap();
        let err = b.reserve("t2", 4096).await.unwrap_err().to_string();
        assert!(err.contains("host's build capacity stayed busy"), "{err}");
        let err = b.reserve("t1", 4096).await.unwrap_err().to_string();
        assert!(
            err.contains("this account's other running builds (4096 MiB)"),
            "{err}"
        );
        assert_eq!(queued(&b), 0, "timed-out waiters leave the queue");
        drop(held);
        b.reserve("t2", 4096)
            .await
            .expect("budget intact after timeouts");
    }

    #[tokio::test]
    async fn a_cancelled_head_unblocks_the_next_waiter() {
        let b = Arc::new(BuildMemBudget::new(8192, Duration::from_secs(5)));
        let held = b.reserve("busy", 4096).await.unwrap();
        let big = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("big", 8192).await })
        };
        while queued(&b) < 1 {
            tokio::task::yield_now().await;
        }
        let small = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("small", 4096).await })
        };
        while queued(&b) < 2 {
            tokio::task::yield_now().await;
        }
        big.abort();
        let _ = big.await;
        let s = tokio::time::timeout(Duration::from_secs(1), small)
            .await
            .expect("the head left, so the next one fits")
            .unwrap()
            .unwrap();
        drop((held, s));
    }
}
