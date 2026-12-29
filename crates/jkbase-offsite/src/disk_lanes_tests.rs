//! The two disk lanes side by side: never two snapshots, no small disk behind a big one's upload, and
//! a disk that crosses from one to the other copied once.

use super::disk_copy::{Outcome, Skip, Turn};
use super::disk_limits::{DiskLimits, FsRoom};
use super::disk_round::{DiskLane, DiskReport, DiskState, Size};
use super::disk_stand_in::{MB, Rig, limits, rig};
use jkbase_control::store::Project;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

/// Disks of [`Rig::project`] have 2 MB in use, those of [`big`] 3.
const SMALL: u64 = 5 * MB as u64 / 2;

fn state(limits: DiskLimits) -> DiskState {
    DiskState::with(DiskLimits {
        small: SMALL,
        ..limits
    })
}

/// Fill the hole of `id`'s disk.
fn grow(r: &Rig, id: &str) {
    let image = File::options().write(true).open(r.devices.image(id));
    let image = image.unwrap();
    image.write_all_at(&vec![2; MB], MB as u64).unwrap();
    image.sync_all().unwrap();
}

fn big(r: &Rig, id: &str, tenant: &str) -> Project {
    let (p, _) = r.project(id, tenant);
    grow(r, id);
    p
}

async fn round(r: &Rig, state: &DiskState, lane: &mut DiskLane) -> DiskReport {
    let (devices, ended) = (r.devices(), Duration::from_secs(20));
    let round = r.worker.disks_round(&devices, state, lane);
    timeout(ended, round).await.expect("it waits").unwrap()
}

fn done(report: &DiskReport) -> Vec<(&str, Outcome)> {
    let done = report.done.iter();
    done.map(|(p, o)| (p.as_str(), *o)).collect()
}

/// While a big disk is uploaded the small ones go, and the room its sealed file takes is counted.
#[tokio::test]
async fn small_disks_do_not_wait_for_a_big_ones_upload() {
    let r = rig().await;
    big(&r, "big", "a");
    r.project("s1", "a");
    r.project("s2", "b");
    // Once tight, just enough for a small copy with nothing else in the work dir.
    let work = r.worker.setup.work_dir.clone();
    let tight = Arc::new(AtomicBool::new(false));
    let is_tight = tight.clone();
    let small = r.devices().disk("s1").await.unwrap().unwrap();
    let room = move |_: &std::path::Path| {
        let files = std::fs::read_dir(&work)?.flatten();
        let taken: u64 = files.map(|f| f.metadata().map_or(0, |m| m.len())).sum();
        // A fifth of 10 stays free.
        let just = small.area_bytes + small.allocated + 2;
        Ok(FsRoom {
            dev: 1,
            total: 10,
            free: match is_tight.load(SeqCst) {
                true => just - taken,
                false => 90 << 30,
            },
        })
    };
    let state = state(DiskLimits {
        room: Arc::new(room),
        ..limits()
    });
    let (mut lane, mut large) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    // Its key first, or that control store is what is held.
    let generation = r.store.project_generation("big").unwrap().unwrap();
    r.worker.sealing_key("big", &generation).await.unwrap();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let smalls = async {
        arrived.notified().await;
        tight.store(true, SeqCst);
        let report = round(&r, &state, &mut lane).await;
        assert_eq!(report.failed.len(), 2, "no room beside the sealed file");
        tight.store(false, SeqCst);
        state.try_all_now();
        let report = round(&r, &state, &mut lane).await;
        assert_eq!(report.done.len(), 2);
        assert_eq!(r.held("r/"), 2, "the big one isn't recorded yet");
        release.notify_one();
    };
    let (report, ()) = tokio::join!(round(&r, &state, &mut large), smalls);
    assert_eq!(done(&report), [("big", Outcome::Copied)]);
    r.assert_nothing_left();
}

/// Both at once, again and again: the stand-in panics at a second snapshot, and the one that waits
/// neither fails, nor finds a snapshot in the way, nor pays for the other's time.
#[tokio::test]
async fn there_are_never_two_snapshots() {
    let r = rig().await;
    for n in 0..3 {
        big(&r, &format!("b{n}"), "a");
        r.project(&format!("s{n}"), "a");
    }
    // Reading takes long enough for the other lane to come by.
    let slow = |_: &str| std::thread::sleep(Duration::from_millis(40));
    *r.devices.on_chunk.lock().unwrap() = Some(Arc::new(slow));
    let state = state(limits());
    let (mut small, mut large) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    let (s, l) = tokio::join!(round(&r, &state, &mut small), round(&r, &state, &mut large));
    for (report, of) in [(s, "s"), (l, "b")] {
        assert!(report.failed.is_empty() && report.in_the_way.is_none());
        let copied = report
            .done
            .iter()
            .filter(|(p, o)| p.starts_with(of) && *o == Outcome::Copied);
        assert_eq!((copied.count(), report.done.len()), (3, 3));
    }
    r.assert_nothing_left();
}

/// The other lane's snapshot is waited for by a copy alone: a round begins, and ends, beside it, and
/// calls nothing occupied.
#[tokio::test]
async fn a_round_does_not_wait_for_the_other_lanes_snapshot() {
    let r = rig().await;
    let state = state(limits());
    let _others = state.shared.snapshot.lock().await;
    r.devices.said().occupied = true;
    let report = round(&r, &state, &mut DiskLane::new(Size::Small)).await;
    assert_eq!(report.in_the_way, None);
}

/// The other lane's snapshot begins while a round looks for one: that isn't in the way either.
#[tokio::test]
async fn the_other_lanes_snapshot_that_begins_meanwhile_is_not_in_the_way() {
    let r = rig().await;
    let state = state(limits());
    let (looked, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *r.devices.hold_occupied.lock().unwrap() = Some((looked.clone(), go_on.clone()));
    let other = async {
        looked.notified().await;
        let its_snapshot = state.shared.snapshot.lock().await;
        r.devices.said().occupied = true;
        go_on.notify_one();
        its_snapshot
    };
    let mut lane = DiskLane::new(Size::Small);
    let (report, _its_snapshot) = tokio::join!(round(&r, &state, &mut lane), other);
    assert_eq!(report.in_the_way, None);
}

/// Tokio's clock stands still from here, however busy the machine: a blocking task keeps it from
/// moving by itself while real files and sockets are waited for. Dropped, or after a minute, it goes
/// on, so that what hangs still meets its timeout.
fn stop_the_clock() -> std::sync::mpsc::Sender<()> {
    let (stopped, dropped) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || dropped.recv_timeout(Duration::from_secs(60)));
    tokio::time::pause();
    stopped
}

/// Waiting for the other lane's snapshot costs an owner nothing.
#[tokio::test]
async fn a_wait_for_the_other_lane_is_not_charged() {
    let r = rig().await;
    for (id, tenant) in [
        ("a1", "a"),
        ("a2", "a"),
        ("b1", "b"),
        ("b2", "b"),
        ("b3", "b"),
    ] {
        r.project(id, tenant);
    }
    let turn = Duration::from_secs(3);
    let state = state(DiskLimits { turn, ..limits() });
    let mut lane = DiskLane::new(Size::Small);
    // Taken once `a1`'s turn has begun, as the other lane may.
    let generation = r.store.project_generation("a1").unwrap().unwrap();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    assert!(
        r.store
            .project_data_key("a1", &generation, &r.worker.setup.keys.host_key)
            .is_ok()
    );
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let _stopped = stop_the_clock();
    let other = async {
        arrived.notified().await;
        let mut its_snapshot = state.shared.snapshot.lock().await;
        release.notify_one();
        // Let go, the lock is `a1`'s at once if it waits for it. It learns that only after this task has
        // moved the clock, so the wait is all the time there is.
        loop {
            drop(its_snapshot);
            match state.shared.snapshot.try_lock() {
                Ok(still_ours) => its_snapshot = still_ours,
                Err(_) => break,
            }
            tokio::task::yield_now().await;
        }
        // Two turns are free.
        tokio::time::advance(turn * 2 + turn / 5).await;
    };
    let (report, ()) = tokio::join!(round(&r, &state, &mut lane), other);
    let order: Vec<&str> = done(&report).iter().map(|(p, _)| *p).collect();
    assert_eq!(order, ["a1", "b1", "a2", "b2", "b3"]);
}

/// Grown past the small lane's size before its freeze, it is the large lane's, and copied once.
#[tokio::test]
async fn a_disk_that_grows_meanwhile_is_copied_once_by_the_other_lane() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let state = state(limits());
    let (mut small, mut large) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    // While its key's control store is sent.
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let grows = async {
        arrived.notified().await;
        grow(&r, "p");
        // The other lane sees a big disk now, and that it isn't its own yet.
        assert!(round(&r, &state, &mut large).await.done.is_empty());
        release.notify_one();
    };
    let (report, ()) = tokio::join!(round(&r, &state, &mut small), grows);
    assert_eq!(done(&report), [("p", Outcome::Skipped(Skip::Grown))]);
    assert!(r.log().is_empty(), "frozen by the small lane");
    let report = round(&r, &state, &mut large).await;
    assert_eq!(done(&report), [("p", Outcome::Copied)]);
    for lane in [&mut small, &mut large] {
        assert!(round(&r, &state, lane).await.done.is_empty());
    }
    assert_eq!(r.copies(&item).len(), 1);
}

/// Found big and shrunk before its turn, it stays where it is, and isn't passed to and fro.
#[tokio::test]
async fn a_disk_that_shrinks_meanwhile_is_copied_once_by_its_lane() {
    let r = rig().await;
    big(&r, "p", "t");
    let state = state(limits());
    let (mut small, mut large) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    assert!(round(&r, &state, &mut small).await.done.is_empty());
    std::fs::remove_file(r.devices.image("p")).unwrap();
    std::fs::write(r.devices.image("p"), vec![1; MB]).unwrap();
    assert!(round(&r, &state, &mut small).await.done.is_empty());
    let report = round(&r, &state, &mut large).await;
    assert_eq!(done(&report), [("p", Outcome::Copied)]);
    assert!(round(&r, &state, &mut small).await.done.is_empty());
}

/// One lane saw a small disk long ago, the other has copied it since: nothing is left to do.
#[tokio::test]
async fn a_disk_both_lanes_look_at_is_copied_once() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let state = state(limits());
    let (mut small, mut large) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    let (looked, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *r.devices.hold_look.lock().unwrap() = Some((looked.clone(), go_on.clone()));
    let other = async {
        looked.notified().await;
        grow(&r, "p");
        let report = round(&r, &state, &mut large).await;
        assert_eq!(done(&report), [("p", Outcome::Copied)]);
        go_on.notify_one();
    };
    let (report, ()) = tokio::join!(round(&r, &state, &mut small), other);
    assert!(report.done.is_empty());
    assert_eq!(r.copies(&item).len(), 1);
}

/// Turned off while it waits for the other lane's snapshot, a disk isn't frozen at all.
#[tokio::test]
async fn turned_off_while_it_waits_a_disk_is_not_frozen() {
    let r = rig().await;
    let (p, item) = r.project("p", "t");
    let (state, devices) = (state(limits()), r.devices());
    let others = state.shared.snapshot.lock().await;
    let turn = Turn::default();
    let copy = (r.worker).copy_disk(&devices, &state.shared, &p, item, &turn);
    let off = async {
        while r.worker.nothing_in_flight() {
            sleep(Duration::from_millis(1)).await;
        }
        Rig::turn_off(&r.store, &p);
        drop(others);
    };
    let (copied, ()) = tokio::join!(copy, off);
    assert_eq!(copied.unwrap(), Outcome::Skipped(Skip::Off));
    assert!(r.log().is_empty());
}

/// A disk too big for any copy is said at once and then left alone for half a day.
#[tokio::test]
async fn a_disk_too_big_is_not_tried_every_few_minutes() {
    let r = rig().await;
    big(&r, "p", "t");
    let state = state(DiskLimits {
        pace: jkbase_pace::ReadLimit::bytes_per_sec(1),
        ..limits()
    });
    let mut large = DiskLane::new(Size::Large);
    assert_eq!(round(&r, &state, &mut large).await.failed.len(), 1);
    assert!(r.log().is_empty(), "frozen for nothing");
    assert!(state.next_retry(Size::Large) > Duration::from_secs(11 * 60 * 60));
}

/// The whole job: both lanes run, and a disk handed over wakes the large one.
#[tokio::test]
async fn both_lanes_run_and_one_wakes_the_other() {
    let mut r = rig().await;
    r.worker.tick = Duration::from_secs(3600);
    big(&r, "big", "t");
    r.project("small", "t");
    let state = state(limits());
    let devices = r.devices();
    let lanes = async {
        tokio::join!(
            r.worker.disk_lane(&devices, &state, Size::Small),
            r.worker.disk_lane(&devices, &state, Size::Large)
        )
    };
    let copies = |n: usize| {
        let r = &r;
        async move {
            while r.held("r/") < n {
                sleep(Duration::from_millis(10)).await;
            }
        }
    };
    let test = async {
        copies(2).await;
        // Both asleep for an hour now.
        sleep(Duration::from_millis(200)).await;
        let (_, item) = r.project("late", "t");
        state.hand_over(item);
        copies(3).await;
    };
    tokio::select! {
        _ = lanes => unreachable!(),
        ended = timeout(Duration::from_secs(20), test) => ended.expect("a lane sleeps on"),
    }
}
