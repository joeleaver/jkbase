use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// A capacity the test moves by hand; `u64::MAX` stands for "unknown" (`None`).
fn movable(start: u64) -> (Arc<AtomicU64>, CapacityFn) {
    let cap = Arc::new(AtomicU64::new(start));
    let c = cap.clone();
    let f: CapacityFn = Box::new(move || match c.load(Ordering::SeqCst) {
        u64::MAX => None,
        n => Some(n),
    });
    (cap, f)
}

/// Disk's rule: never fits even with every holding returned.
fn never_fits(units: u64, capacity: u64, held: u64) -> bool {
    crate::build_disk_budget::never_fits(units, capacity, held)
}

/// A sampled capacity, re-read every `every`.
fn sampled(sample: CapacityFn, every: Duration) -> Capacity {
    Capacity::Sampled {
        sample,
        every,
        never_fits,
    }
}

/// A sampled capacity whose waiters only re-sample on enqueue, release and leave.
fn sampled_rarely(sample: CapacityFn) -> Capacity {
    sampled(sample, Duration::from_secs(3600))
}

async fn not_admitted(b: &FairBudget, tenant: &str, units: u64) -> bool {
    tokio::time::timeout(Duration::from_millis(50), b.reserve(tenant, units))
        .await
        .is_err()
}

#[tokio::test]
async fn holdings_are_subtracted_from_each_fresh_sample() {
    let (cap, f) = movable(100);
    let b = FairBudget::new(Duration::from_secs(5), sampled_rarely(f));
    let a = b.reserve("t1", 60).await.unwrap();
    assert!(not_admitted(&b, "t2", 60).await, "100 - 60 held leaves 40");
    let c = b.reserve("t2", 40).await.unwrap();
    assert_eq!(b.held(), 100);
    // The capacity shrinks under the holders (something else filled the disk): nothing new
    // fits, and the arithmetic saturates rather than wrapping.
    cap.store(50, Ordering::SeqCst);
    assert!(not_admitted(&b, "t3", 1).await);
    drop((a, c));
    assert_eq!((b.held(), b.holders(), b.queued()), (0, 0, 0));
    b.reserve("t3", 50)
        .await
        .expect("released units are reusable");
}

#[tokio::test]
async fn an_unknown_capacity_admits_nobody_until_a_sample_succeeds() {
    let (cap, f) = movable(u64::MAX);
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        sampled(f, Duration::from_millis(10)),
    ));
    assert!(not_admitted(&b, "t1", 1).await, "fail closed");
    let w = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("t1", 10).await })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    cap.store(10, Ordering::SeqCst);
    let r = tokio::time::timeout(Duration::from_secs(1), w)
        .await
        .expect("the periodic resample admits it once the capacity is known")
        .unwrap()
        .unwrap();
    drop(r);
}

#[tokio::test]
async fn room_gained_on_its_own_is_noticed_while_waiting() {
    let (cap, f) = movable(10);
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        sampled(f, Duration::from_millis(10)),
    ));
    // Held for the whole test, so the waiter can fit once this returns (never refused as
    // never-fitting) but is only admitted by room that frees on its own.
    let _held = b.reserve("t0", 10).await.unwrap();
    let w = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("t1", 10).await })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(50), async {
            while b.queued() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok(),
        "the waiter never queued"
    );
    cap.store(20, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), w)
        .await
        .expect("admitted without any release")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn timing_out_reports_the_tenants_own_holdings_and_leaves_the_queue() {
    let (_cap, f) = movable(10);
    let b = FairBudget::new(
        Duration::from_millis(30),
        sampled(f, Duration::from_millis(10)),
    );
    let held = b.reserve("t1", 10).await.unwrap();
    let own_held = |d: Denied| match d {
        Denied::WaitedOut(w) => w.own_held,
        Denied::NeverFits => panic!("it fits once t1 releases"),
    };
    assert_eq!(own_held(b.reserve("t1", 5).await.unwrap_err()), 10);
    assert_eq!(own_held(b.reserve("t2", 5).await.unwrap_err()), 0);
    assert_eq!(b.queued(), 0);
    drop(held);
    b.reserve("t2", 10)
        .await
        .expect("budget intact after timeouts");
}

#[tokio::test]
async fn a_pinned_head_holds_its_room_against_a_smaller_later_request() {
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        Capacity::Fixed(100),
    ));
    let held = b.reserve("busy", 60).await.unwrap();
    let big = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("big", 80).await })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    assert!(
        not_admitted(&b, "small", 10).await,
        "40 free, but pinned for `big`"
    );
    drop(held);
    let r = tokio::time::timeout(Duration::from_secs(1), big)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(r);
}

#[tokio::test]
async fn a_pinned_head_the_capacity_shrank_under_is_refused_and_unpins() {
    let (cap, f) = movable(100);
    // Re-sampled often: a head is refused only once its misfit outlasts a re-sample.
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        sampled(f, Duration::from_millis(30)),
    ));
    let held = b.reserve("busy", 10).await.unwrap();
    let big = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("big", 95).await })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    assert!(
        not_admitted(&b, "small", 5).await,
        "90 free, but pinned for `big`"
    );
    // The disk fills under the pinned head: 95 > 50 + the 10 held, so it can never fit.
    cap.store(50, Ordering::SeqCst);
    let small = b.reserve("small", 5);
    let small = tokio::time::timeout(Duration::from_secs(1), small)
        .await
        .expect("a persisting misfit refuses the head, and `small` fits in the 40 left")
        .unwrap();
    let refused = tokio::time::timeout(Duration::from_secs(1), big)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(refused, Err(Denied::NeverFits)), "{refused:?}");
    assert_eq!(b.queued(), 0);
    drop((held, small));
    assert_eq!(b.held(), 0);
}

#[tokio::test]
async fn a_fixed_capacity_never_refuses_a_waiter_at_dispatch() {
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        Capacity::Fixed(100),
    ));
    let held = b.reserve("busy", 90).await.unwrap();
    let big = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("big", 100).await })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    assert!(!big.is_finished(), "it waits for the release, as before");
    drop(held);
    let r = tokio::time::timeout(Duration::from_secs(1), big)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(r.units(), 100);
}

#[tokio::test]
async fn a_split_off_part_is_held_and_released_on_its_own() {
    let b = FairBudget::new(Duration::from_secs(5), Capacity::Fixed(100));
    let mut whole = b.reserve("t1", 60).await.unwrap();
    let part = whole.split_off(25);
    assert_eq!((whole.units(), part.units(), b.held()), (35, 25, 60));
    drop(whole);
    assert_eq!(b.held(), 25, "the split-off part is still held");
    assert!(not_admitted(&b, "t2", 80).await);
    drop(part);
    assert_eq!((b.held(), b.holders()), (0, 0));
    let mut r = b.reserve("t2", 10).await.unwrap();
    assert_eq!(
        r.split_off(u64::MAX).units(),
        10,
        "a split takes at most what is held"
    );
}

/// A scalable request takes the most steps that fit when its turn comes, at least `min`, and
/// waits (holding nothing) while even `min` doesn't fit.
#[tokio::test]
async fn a_scalable_request_takes_the_steps_that_fit_now() {
    let b = Arc::new(FairBudget::new(
        Duration::from_secs(5),
        Capacity::Fixed(100),
    ));
    let want = Want {
        min: 30,
        step: 20,
        extra: 3,
    };
    assert_eq!(want.grant(29), None);
    assert_eq!(want.grant(49), Some(30));
    assert_eq!(want.grant(70), Some(70));
    assert_eq!(want.grant(u64::MAX), Some(90), "never past `extra` steps");
    let held = b.reserve("busy", 45).await.unwrap();
    let r = b.reserve_scaled("t1", want).await.unwrap();
    assert_eq!(r.units(), 50, "55 free: `min` and one step");
    let waiting = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve_scaled("t2", want).await })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(b.held(), 95, "the waiter holds nothing");
    drop(held);
    let r2 = tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        r2.units(),
        50,
        "50 free once `busy` left: `min` and one step"
    );
    drop((r, r2));
    assert_eq!(b.held(), 0);
}
