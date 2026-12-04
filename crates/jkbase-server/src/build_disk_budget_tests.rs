use super::*;
use std::sync::Mutex;

const GIB: u64 = 1 << 30;

/// A probe the test moves by hand.
struct Movable(Mutex<std::io::Result<DiskSample>>);

impl Movable {
    fn new(free: u64, reserve: u64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Ok(sample(free, reserve)))))
    }
    fn set(&self, to: std::io::Result<DiskSample>) {
        *self.0.lock().unwrap() = to;
    }
}

impl DiskProbe for Movable {
    fn sample(&self) -> std::io::Result<DiskSample> {
        match &*self.0.lock().unwrap() {
            Ok(s) => Ok(*s),
            Err(e) => Err(std::io::Error::from(e.kind())),
        }
    }
}

fn sample(free: u64, reserve: u64) -> DiskSample {
    DiskSample {
        free_bytes: free,
        reserve_bytes: reserve,
    }
}

/// How often the test budgets re-sample: short, so a refusal that needs two samples is quick.
const EVERY: Duration = Duration::from_millis(20);

fn budget(probe: Arc<dyn DiskProbe>, wait: Duration) -> Arc<BuildDiskBudget> {
    Arc::new(BuildDiskBudget::with_resample(probe, wait, EVERY))
}

async fn not_admitted(b: &BuildDiskBudget, tenant: &str, bytes: u64) -> bool {
    tokio::time::timeout(
        Duration::from_millis(50),
        b.reserve(tenant, DiskHolder::BuildVm(None), bytes),
    )
    .await
    .is_err()
}

#[test]
fn capacity_is_free_minus_reserve_and_saturates() {
    assert_eq!(sample(100 * GIB, 30 * GIB).capacity(), 70 * GIB);
    assert_eq!(
        sample(10 * GIB, 30 * GIB).capacity(),
        0,
        "reserve above free: no room"
    );
    assert_eq!(sample(u64::MAX, 0).capacity(), u64::MAX);
}

#[test]
fn never_fits_counts_what_running_builds_would_return() {
    assert!(!never_fits(10, 10, 0, 0));
    assert!(never_fits(11, 10, 0, 0));
    assert!(!never_fits(30, 10, 20, 0), "fits once the holders return");
    assert!(
        !never_fits(u64::MAX, u64::MAX, 5, 0),
        "saturates, never wraps"
    );
    // Its own job's 20 stay held: 70 - 20 is all it can ever get.
    assert!(never_fits(60, 70, 0, 20));
    assert!(!never_fits(50, 70, 0, 20));
    assert!(never_fits(1, 0, 0, 5), "saturates at zero, never wraps");
}

#[test]
fn statvfs_overflow_and_failure_are_errors() {
    assert_eq!(blocks_to_bytes(10, 4096).unwrap(), 40960);
    assert!(blocks_to_bytes(u64::MAX, 2).is_err());
    let probe = HostDiskProbe {
        data_dir: PathBuf::from("/nonexistent/jkbase-disk-probe"),
        floor_bytes: 0,
    };
    assert!(
        probe.sample().is_err(),
        "statvfs of a missing dir fails, never 0 or guessed"
    );
}

#[test]
fn host_reserve_is_the_floor_plus_every_data_disks_unallocated_remainder() {
    let dir = std::env::temp_dir().join(format!("jkb-disk-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("data-disks")).unwrap();
    let disk = dir.join("data-disks/p.img");
    std::fs::File::create(&disk).unwrap().set_len(GIB).unwrap();
    let probe = HostDiskProbe {
        data_dir: dir.clone(),
        floor_bytes: 7 * GIB,
    };
    let s = probe.sample().unwrap();
    let allocated = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&disk).unwrap().blocks() * 512
    };
    assert_eq!(s.reserve_bytes, 7 * GIB + GIB - allocated);
    assert!(s.free_bytes > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unreadable_disk_refuses_builds_and_admits_no_waiter() {
    let probe = Movable::new(100 * GIB, 0);
    let b = budget(probe.clone(), Duration::from_secs(5));
    let held = b
        .reserve("t1", DiskHolder::BuildVm(None), 100 * GIB)
        .await
        .unwrap();
    let waiter = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("t2", DiskHolder::BuildVm(None), 50 * GIB).await })
    };
    while b.budget.queued() < 1 {
        tokio::task::yield_now().await;
    }
    probe.set(Err(std::io::ErrorKind::Other.into()));
    // A new build is refused at once, with a neutral message.
    let err = b
        .reserve("t3", DiskHolder::BuildVm(None), GIB)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, UNREADABLE);
    // The release can't be measured against anything: the waiter stays queued.
    drop(held);
    assert!(!waiter.is_finished());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "fail closed: nobody admitted blind");
    assert_eq!(b.budget.held_total(), 0);
    waiter.abort();
}

#[tokio::test]
async fn a_vm_that_can_never_fit_is_refused_at_the_next_sample_without_host_detail() {
    let b = budget(Movable::new(40 * GIB, 16 * GIB), Duration::from_secs(5));
    let err = b
        .reserve("t1", DiskHolder::BuildVm(None), 30 * GIB)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("needs 30.0 GiB of build disk"), "{err}");
    assert!(
        !err.contains("24.0") && !err.contains("40.0") && !err.contains("16.0"),
        "host free leaked: {err}"
    );
    assert_eq!(b.budget.queued(), 0);
}

#[tokio::test]
async fn a_pinned_head_the_disk_filled_under_is_refused_and_the_rest_proceed() {
    // 100 GiB free, no reserve. `busy` holds 10; a 54 GiB head pins behind it (90 free).
    let probe = Movable::new(100 * GIB, 0);
    let b = budget(probe.clone(), Duration::from_secs(3600));
    let busy = b
        .reserve("busy", DiskHolder::BuildVm(None), 10 * GIB)
        .await
        .unwrap();
    let filler = b
        .reserve("filler", DiskHolder::BuildVm(None), 40 * GIB)
        .await
        .unwrap();
    let head = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("head", DiskHolder::BuildVm(None), 54 * GIB).await })
    };
    while b.budget.queued() < 1 {
        tokio::task::yield_now().await;
    }
    assert!(not_admitted(&b, "other", GIB).await, "pinned for the head");
    // Something else fills the disk: 30 GiB free. 54 > 30 + the 50 held is false: the head
    // might still fit once the holders exit, so it keeps waiting.
    probe.set(Ok(sample(30 * GIB, 0)));
    assert!(not_admitted(&b, "other", GIB).await, "it might still fit");
    // `busy` exits: the release re-samples. 54 > 2 + the 40 still held: it can never fit.
    probe.set(Ok(sample(2 * GIB, 0)));
    drop(busy);
    let err = tokio::time::timeout(Duration::from_secs(1), head)
        .await
        .expect("refused once the misfit persists a sample, not after max_wait")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("needs 54.0 GiB of build disk"), "{err}");
    assert!(
        !err.contains("2.0 GiB") && !err.contains("40.0"),
        "host detail leaked: {err}"
    );
    // Unpinned: a build that fits proceeds at once instead of waiting out max_wait.
    probe.set(Ok(sample(60 * GIB, 0)));
    let other = tokio::time::timeout(
        Duration::from_secs(1),
        b.reserve("other", DiskHolder::BuildVm(None), GIB),
    )
    .await
    .expect("nobody is pinned any more")
    .unwrap();
    assert_eq!(b.budget.queued(), 0);
    drop((other, filler));
}

#[tokio::test]
async fn reservations_admitted_together_cannot_overcommit_one_sample() {
    // 100 GiB free, 20 reserve: 80 GiB of room, sampled the same for both.
    let b = budget(
        Movable::new(100 * GIB, 20 * GIB),
        Duration::from_millis(100),
    );
    let (x, y) = tokio::join!(
        b.reserve("t1", DiskHolder::BuildVm(None), 50 * GIB),
        b.reserve("t2", DiskHolder::BuildVm(None), 50 * GIB)
    );
    assert_eq!(
        [x.is_ok(), y.is_ok()].iter().filter(|ok| **ok).count(),
        1,
        "the second is measured against the first's reservation, not the bare sample"
    );
    assert_eq!(b.budget.held_total(), 50 * GIB);
    drop((x, y));
    assert_eq!(b.budget.held_total(), 0);
}

#[tokio::test]
async fn a_reservation_is_released_on_drop_cancel_and_panic() {
    let b = budget(Movable::new(10 * GIB, 0), Duration::from_secs(5));
    drop(
        b.reserve("t1", DiskHolder::BuildVm(None), 10 * GIB)
            .await
            .unwrap(),
    );
    assert_eq!(b.budget.held_total(), 0, "drop");
    // A target that panics while holding its reservation.
    let r = {
        let b = b.clone();
        tokio::spawn(async move {
            let _r = b
                .reserve("t1", DiskHolder::BuildVm(None), 10 * GIB)
                .await
                .unwrap();
            panic!("target panicked mid-build");
        })
    };
    assert!(r.await.is_err());
    assert_eq!(b.budget.held_total(), 0, "panic");
    // A target cancelled while holding it (the deploy aborted).
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let t = {
        let b = b.clone();
        tokio::spawn(async move {
            let _r = b
                .reserve("t1", DiskHolder::BuildVm(None), 10 * GIB)
                .await
                .unwrap();
            let _ = tx.send(());
            std::future::pending::<()>().await;
        })
    };
    rx.await.unwrap();
    assert_eq!(b.budget.held_total(), 10 * GIB);
    t.abort();
    let _ = t.await;
    assert_eq!(
        (b.budget.held_total(), b.budget.holders()),
        (0, 0),
        "cancel"
    );
}

#[tokio::test]
async fn a_tenant_with_nothing_running_goes_before_anothers_backlog() {
    let b = budget(Movable::new(20 * GIB, 0), Duration::from_secs(5));
    let first = b
        .reserve("greedy", DiskHolder::BuildVm(None), 10 * GIB)
        .await
        .unwrap();
    let _second = b
        .reserve("greedy", DiskHolder::BuildVm(None), 10 * GIB)
        .await
        .unwrap();
    let mut backlog = Vec::new();
    for _ in 0..3 {
        let b = b.clone();
        backlog.push(tokio::spawn(async move {
            b.reserve("greedy", DiskHolder::BuildVm(None), 10 * GIB)
                .await
        }));
    }
    while b.budget.queued() < 3 {
        tokio::task::yield_now().await;
    }
    let victim = {
        let b = b.clone();
        tokio::spawn(async move {
            b.reserve("victim", DiskHolder::BuildVm(None), 10 * GIB)
                .await
        })
    };
    while b.budget.queued() < 4 {
        tokio::task::yield_now().await;
    }
    drop(first);
    let v = tokio::time::timeout(Duration::from_secs(1), victim)
        .await
        .expect("the victim gets the first freed room")
        .unwrap()
        .unwrap();
    assert_eq!(b.budget.queued(), 3, "no greedy waiter went first");
    drop(v);
    for h in backlog {
        h.abort();
    }
}

#[tokio::test]
async fn waiting_is_bounded_and_says_whose_builds_were_in_the_way() {
    let b = budget(Movable::new(10 * GIB, 0), Duration::from_millis(50));
    let held = b
        .reserve("t1", DiskHolder::BuildVm(None), 10 * GIB)
        .await
        .unwrap();
    let err = b
        .reserve("t2", DiskHolder::BuildVm(None), 5 * GIB)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("build disk stayed busy"), "{err}");
    let err = b
        .reserve("t1", DiskHolder::BuildVm(None), 5 * GIB)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("this account's other running builds (10.0 GiB)"),
        "{err}"
    );
    assert_eq!(b.budget.queued(), 0);
    drop(held);
    assert!(
        !not_admitted(&b, "t2", 10 * GIB).await,
        "budget intact after timeouts"
    );
}

#[test]
fn capture_headroom_ignores_reservations_but_not_the_reserve() {
    let b = BuildDiskBudget::new(Movable::new(50 * GIB, 20 * GIB), Duration::from_secs(5));
    assert_eq!(b.capture_headroom().unwrap(), 30 * GIB);
    let b = BuildDiskBudget::new(
        Arc::new(FixedProbe(Err(std::io::ErrorKind::PermissionDenied))),
        Duration::from_secs(5),
    );
    assert!(b.capture_headroom().is_err());
}

/// B3: a free-space dip between two samples (a log rotation, another writer's temp file) must
/// not refuse a build for good. Only a misfit that persists across a re-sample is refused.
#[tokio::test]
async fn a_momentary_dip_does_not_refuse_a_new_build() {
    let probe = Movable::new(2 * GIB, 0);
    let b = Arc::new(BuildDiskBudget::with_resample(
        probe.clone(),
        Duration::from_secs(5),
        Duration::from_millis(200),
    ));
    let r = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("t1", DiskHolder::BuildVm(None), 10 * GIB).await })
    };
    // The first sample can never fit it; the disk recovers before the re-sample.
    tokio::time::sleep(Duration::from_millis(50)).await;
    probe.set(Ok(sample(100 * GIB, 0)));
    let held = tokio::time::timeout(Duration::from_secs(2), r)
        .await
        .expect("admitted at the re-sample")
        .unwrap()
        .expect("a momentary dip is not a refusal");
    assert_eq!(held.units(), 10 * GIB);
}

#[tokio::test]
async fn a_momentary_dip_does_not_refuse_a_queued_build() {
    // A 60 GiB waiter queues behind a 50 GiB holder on a 100 GiB disk.
    let probe = Movable::new(100 * GIB, 0);
    let b = Arc::new(BuildDiskBudget::with_resample(
        probe.clone(),
        Duration::from_secs(5),
        Duration::from_millis(300),
    ));
    let holder = b
        .reserve("busy", DiskHolder::BuildVm(None), 50 * GIB)
        .await
        .unwrap();
    let waiter = {
        let b = b.clone();
        tokio::spawn(async move { b.reserve("big", DiskHolder::BuildVm(None), 60 * GIB).await })
    };
    while b.budget.queued() < 1 {
        tokio::task::yield_now().await;
    }
    // A dip: 5 GiB free, so 60 > 5 + 50 held reads as "can never fit"…
    probe.set(Ok(sample(5 * GIB, 0)));
    drop(holder);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "one misfit sample is not a refusal");
    // …but the disk recovers before the next sample.
    probe.set(Ok(sample(100 * GIB, 0)));
    let r = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("admitted at the next sample")
        .unwrap()
        .expect("the dip did not refuse it");
    assert_eq!(r.units(), 60 * GIB);
}

#[tokio::test]
async fn job_files_are_named_as_such_when_refused() {
    let b = budget(Movable::new(40 * GIB, 16 * GIB), Duration::from_secs(5));
    let err = b
        .reserve("t1", DiskHolder::JobFiles(Group::fresh()), 30 * GIB)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("30.0 GiB of build disk"), "{err}");
    assert!(!err.contains("build VM"), "{err}");
}

/// The job's own files are released only when the job ends, so a VM that fits only if they
/// came back is refused, not pinned as the head for `max_wait` with every tenant behind it.
#[tokio::test]
async fn a_vm_that_fits_only_if_its_own_jobs_files_return_is_refused() {
    let b = budget(Movable::new(70 * GIB, 0), Duration::from_secs(3600));
    let job = Group::fresh();
    let _files = b
        .reserve("t1", DiskHolder::JobFiles(job), 20 * GIB)
        .await
        .unwrap();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        b.reserve("t1", DiskHolder::BuildVm(Some(job)), 60 * GIB),
    )
    .await
    .expect("refused at once, not left waiting")
    .unwrap_err()
    .to_string();
    assert!(err.contains("60.0 GiB of build disk"), "{err}");
    assert!(!err.contains("70.0") && !err.contains("50.0"), "names no host figure: {err}");
    // Nobody is held up behind it.
    assert_eq!(b.queued(), 0);
    tokio::time::timeout(
        Duration::from_secs(2),
        b.reserve("t2", DiskHolder::BuildVm(None), 40 * GIB),
    )
    .await
    .expect("another tenant is admitted")
    .unwrap();
}

/// A job's growth never queues behind its own pinned VM (the VM's sibling targets may be waiting
/// on that growth to release what the VM needs); and growth that leaves the pinned VM unable to
/// ever fit gets it refused at dispatch.
#[tokio::test]
async fn a_jobs_growth_goes_ahead_of_its_own_pinned_vm() {
    let b = budget(Movable::new(100 * GIB, 0), Duration::from_secs(3600));
    let job = Group::fresh();
    let other = b
        .reserve("t2", DiskHolder::BuildVm(None), 30 * GIB)
        .await
        .unwrap();
    let _files = b
        .reserve("t1", DiskHolder::JobFiles(job), 10 * GIB)
        .await
        .unwrap();
    // 85 > 60 of room, but fits once t2's VM returns (100 + 30 - 10): pinned, waiting.
    let vm = {
        let b = b.clone();
        tokio::spawn(async move {
            b.reserve("t1", DiskHolder::BuildVm(Some(job)), 85 * GIB)
                .await
        })
    };
    while b.queued() < 1 {
        tokio::task::yield_now().await;
    }
    let grown = tokio::time::timeout(
        Duration::from_secs(2),
        b.reserve("t1", DiskHolder::JobFiles(job), 50 * GIB),
    )
    .await
    .expect("growth is not queued behind the job's own VM")
    .unwrap();
    assert_eq!(grown.units(), 50 * GIB);
    // Now 60 of the job's stay held: 100 + 30 - 60 < 85, so the VM can never fit.
    let err = tokio::time::timeout(Duration::from_secs(2), vm)
        .await
        .expect("refused, not left pinned")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("85.0 GiB of build disk"), "{err}");
    drop(other);
}
