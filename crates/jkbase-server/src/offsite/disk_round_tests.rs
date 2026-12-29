//! Whose turn it is, how long a failure waits, and the lane from boot to a copy.

use super::*;
use crate::offsite::disk_copy::{DISK_COPIES_PER_DAY, NotFrozen};
use crate::offsite::disk_stand_in::{Rig, limits, rig};
use anyhow::anyhow;
use jkbase_control::store::{CopyFile, SentObject};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::sleep;

const DAY: u64 = 24 * 60 * 60;
const TURN: Duration = Duration::from_secs(1);

/// The lane all disks here are in, and what it shares with the other.
struct Lane {
    state: DiskState,
    lane: DiskLane,
}

fn state() -> Lane {
    Lane {
        state: DiskState::with(limits()),
        lane: DiskLane::new(Size::Small),
    }
}

async fn round(r: &Rig, l: &mut Lane) -> DiskReport {
    let devices = r.devices();
    let round = r.worker.disks_round(&devices, &l.state, &mut l.lane);
    let report = round.await.unwrap();
    r.assert_nothing_left();
    report
}

/// The projects `report` copied, in order.
fn copied(report: &DiskReport) -> Vec<&str> {
    let done = report.done.iter();
    done.filter(|(_, o)| *o == Outcome::Copied)
        .map(|(pid, _)| pid.as_str())
        .collect()
}

/// A copy of `p`'s disk taken `age` seconds ago.
fn copied_before(r: &Rig, p: &Project, age: u64) -> SentObject {
    let generation = p.generation.as_deref().unwrap();
    let item = r.store.disk_backup_item(&p.id, generation).unwrap();
    let sent = SentObject {
        name: format!("r/{age}"),
        version_id: "1".into(),
    };
    let main = CopyFile {
        file_id: "00".repeat(16),
        version_id: "1".into(),
        sealed_size: 1,
        sealed_sha256: "00".repeat(32),
        inner_size: 1,
        encoding: "zstd".into(),
        data_size: 512,
        data_sha256: "00".repeat(32),
    };
    let taken = now_unix() - age;
    r.store
        .record_disk_copy(&item.unwrap(), sent.clone(), taken, main, 512)
        .unwrap();
    sent
}

/// Let what waits be tried now.
fn waited(l: &mut Lane) {
    l.state.try_all_now();
}

/// One owner's many disks cost another a turn each, not a turn a disk.
#[tokio::test]
async fn owners_take_turns_a_disk_at_a_time() {
    let r = rig().await;
    for id in ["a1", "a2", "a3", "a4"] {
        r.project(id, "a");
    }
    r.project("b1", "b");
    r.project("c1", "c");
    let mut state = state();
    let report = round(&r, &mut state).await;
    assert_eq!(copied(&report), ["a1", "b1", "c1", "a2", "a3", "a4"]);
    // None is due any more, and the control store that lists them is.
    assert!(round(&r, &mut state).await.done.is_empty());
    assert!(r.worker.dirty.get());
}

/// A disk that becomes due during a round is next after the turn under way, not after the round.
#[tokio::test]
async fn a_disk_turned_on_meanwhile_need_not_wait_for_the_round() {
    let r = rig().await;
    for id in ["a1", "a2", "a3"] {
        r.project(id, "a");
    }
    let (b, _) = r.project("b1", "b");
    Rig::turn_off(&r.store, &b);
    let (store, generation) = (r.store.clone(), b.generation.unwrap());
    let hook = move |_: &str| {
        let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
        (store.set_disk_backup("b1", &generation, Some(price))).unwrap();
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let report = round(&r, &mut state()).await;
    assert_eq!(copied(&report), ["a1", "b1", "a2", "a3"]);
}

/// A disk that always fails is tried once and then waits: it takes neither its owner's turns nor
/// anybody else's.
#[tokio::test]
async fn one_hostile_disk_delays_nobody() {
    let r = rig().await;
    r.project("a1", "a");
    r.project("a2", "a");
    r.project("b1", "b");
    r.devices.said().broken.insert("a1".into());
    let mut state = state();
    let report = round(&r, &mut state).await;
    assert_eq!(report.failed, [("a1".to_string(), 1)]);
    assert_eq!(copied(&report), ["b1", "a2"]);
    assert!(round(&r, &mut state).await.failed.is_empty(), "too soon");
    waited(&mut state);
    let report = round(&r, &mut state).await;
    assert_eq!(report.failed, [("a1".to_string(), 2)]);
}

/// A turn that ran over is paid for in turns the others get, also while its disk waits to be tried
/// again; nobody else waiting, it is forgiven.
#[tokio::test]
async fn a_turn_that_ran_over_is_paid_for() {
    let r = rig().await;
    for (id, tenant) in [("a1", "a"), ("b1", "b"), ("b2", "b"), ("b3", "b")] {
        r.project(id, tenant);
    }
    r.devices.said().broken.insert("a1".into());
    let mut state = state();
    state
        .lane
        .turns
        .charge(&Owner::Tenant("a".into()), TURN * 3, TURN);
    let report = round(&r, &mut state).await;
    // Two turns sat out.
    assert_eq!(copied(&report), ["b1", "b2", "b3"]);
    let log = r.log();
    let frozen: Vec<&String> = log.iter().filter(|l| l.starts_with("freeze")).collect();
    assert_eq!(
        frozen,
        ["freeze b1 0", "freeze b2 1", "freeze a1 2", "freeze b3 2"]
    );

    // Its failed disk waits, and so does the debt: `c` goes first, twice.
    let a = Owner::Tenant("a".into());
    state.lane.turns.charge(&a, TURN * 3, TURN);
    assert!(round(&r, &mut state).await.done.is_empty());
    r.project("c1", "c");
    r.project("c2", "c");
    r.devices.said().broken.clear();
    waited(&mut state);
    assert_eq!(copied(&round(&r, &mut state).await), ["c1", "c2", "a1"]);

    // Nothing left to try: forgiven.
    state.lane.turns.charge(&a, TURN * 3, TURN);
    assert!(round(&r, &mut state).await.done.is_empty());
    for (id, tenant) in [("a2", "a"), ("c3", "c"), ("c4", "c")] {
        r.project(id, tenant);
    }
    assert_eq!(copied(&round(&r, &mut state).await), ["c3", "a2", "c4"]);
}

/// How long a turn really took is what counts.
#[tokio::test]
async fn a_slow_disk_costs_its_owner_turns() {
    let r = rig().await;
    for id in ["a1", "a2"] {
        r.project(id, "a");
    }
    for id in ["b1", "b2", "b3"] {
        r.project(id, "b");
    }
    let slow = |pid: &str| {
        if pid == "a1" {
            std::thread::sleep(TURN * 3);
        }
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(slow));
    let mut state = state();
    state.state.shared.limits.turn = TURN;
    let report = round(&r, &mut state).await;
    assert_eq!(copied(&report), ["a1", "b1", "b2", "b3", "a2"]);
}

/// A disk that keeps becoming due comes after its owner's others, not before them each time.
#[tokio::test]
async fn an_owners_own_disks_take_turns_too() {
    let r = rig().await;
    let (_, item) = r.project("a1", "a");
    let mut state = state();
    assert_eq!(copied(&round(&r, &mut state).await), ["a1"]);
    let bad = r.copies(&item)[0].record.clone();
    r.store
        .record_copy_verdict(&bad.name, &bad.version_id, false, now_unix())
        .unwrap();
    r.project("a2", "a");
    assert_eq!(copied(&round(&r, &mut state).await), ["a2", "a1"]);
}

#[test]
fn a_failure_waits_twice_as_long_each_time() {
    let minutes: Vec<u64> = (1..=9).map(|n| retry_after(n).as_secs() / 60).collect();
    assert_eq!(minutes, [5, 10, 20, 40, 80, 160, 320, 640, 720]);
    assert_eq!(retry_after(u32::MAX), LAST_RETRY);
}

/// The wait follows the failures in a row; a success ends the row, a skip doesn't, and backups
/// turned on again start anew.
#[tokio::test]
async fn retries_are_timed_by_failures_in_a_row() {
    let r = rig().await;
    let (p, item) = r.project("p", "t");
    let mut state = state();
    let left = |l: &Lane| l.state.waits.borrow()[&item].until - Instant::now();
    for nth in 1..=3 {
        let why = NotFrozen::Failed(anyhow!("no"));
        r.devices.said().refuse.push_back(why);
        waited(&mut state);
        let report = round(&r, &mut state).await;
        assert_eq!(report.failed, [("p".to_string(), nth)]);
        let (left, all) = (left(&state), retry_after(nth));
        assert!(left <= all && left > all - Duration::from_secs(60), "{nth}");
        assert!(state.state.next_retry(Size::Small) <= all);
    }
    r.devices.said().refuse.push_back(NotFrozen::NoDisk);
    waited(&mut state);
    let report = round(&r, &mut state).await;
    assert_eq!(
        report.done,
        [("p".to_string(), Outcome::Skipped(Skip::NoDisk))]
    );
    assert_eq!(state.state.waits.borrow()[&item].failures, 3);
    assert!(left(&state) <= r.worker.tick);
    waited(&mut state);
    assert_eq!(copied(&round(&r, &mut state).await), ["p"]);
    assert!(state.state.waits.borrow().is_empty());

    state.state.failed(item, Duration::ZERO);
    Rig::turn_off(&r.store, &p);
    r.turn_on(&p);
    assert_eq!(copied(&round(&r, &mut state).await), ["p"]);
    assert!(state.state.waits.borrow().is_empty() && state.state.shared.stamps.borrow().is_empty());
}

/// A running VM that isn't to be moved is no failure: looked at every tick, whatever failed before, with
/// one line in the log, and copied as soon as it may be.
#[tokio::test]
async fn a_vm_that_isnt_to_be_moved_waits_without_a_failure() {
    use crate::offsite::disk_answers::Refused;
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let mut state = state();
    let failed = NotFrozen::Failed(anyhow!("no"));
    r.devices.said().refuse.push_back(failed);
    round(&r, &mut state).await;
    for _ in 0..3 {
        let why = NotFrozen::Refused(Refused::Hung);
        r.devices.said().refuse.push_back(why);
        waited(&mut state);
        let report = round(&r, &mut state).await;
        assert!(report.failed.is_empty() && copied(&report).is_empty());
        let wait = state.state.waits.borrow()[&item].until - Instant::now();
        assert!(wait <= r.worker.tick && wait > r.worker.tick / 2);
        assert_eq!(state.state.waits.borrow()[&item].failures, 1);
        assert_eq!(last_try(&r, &item), Some(Some(DiskCopyFailure::Other)));
        assert!(!state.state.is_new(item, Refused::Hung), "told");
    }
    waited(&mut state);
    assert_eq!(copied(&round(&r, &mut state).await), ["p"]);
    assert!(state.state.is_new(item, Refused::Hung));
}

/// What waits and may be tried by now, but isn't due, is nothing to wake up for.
#[tokio::test]
async fn a_wait_that_is_over_does_not_wake_the_lane() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let state = state().state;
    state.sizes.borrow_mut().insert(item, Size::Small);
    state.put_off(item, Duration::ZERO);
    assert_eq!(state.next_retry(Size::Small), Duration::MAX);
}

/// Due a day after the last copy, or at once after one found bad.
#[tokio::test]
async fn a_disk_is_due_daily_or_after_a_bad_copy() {
    let r = rig().await;
    let (fresh, _) = r.project("fresh", "t");
    let (old, _) = r.project("old", "t");
    let (bad, _) = r.project("bad", "t");
    copied_before(&r, &fresh, DAY - 3600);
    copied_before(&r, &old, DAY);
    let sent = copied_before(&r, &bad, 60);
    r.store
        .record_copy_verdict(&sent.name, &sent.version_id, false, now_unix())
        .unwrap();
    let report = round(&r, &mut state()).await;
    assert_eq!(copied(&report), ["bad", "old"]);
}

/// Two copies of one file, both of today, and the older is what was found bad: due at once.
#[tokio::test]
async fn a_disk_is_due_if_any_copy_knows_its_file_to_be_bad() {
    let r = rig().await;
    let (p, item) = r.project("p", "t");
    let older = copied_before(&r, &p, 7200);
    copied_before(&r, &p, 3600);
    let state = state().state;
    assert!(!r.worker.is_due(&state, &item).unwrap());
    r.store
        .record_copy_verdict(&older.name, &older.version_id, false, now_unix())
        .unwrap();
    assert!(r.worker.is_due(&state, &item).unwrap());
}

/// Its copy made, a disk's size is asked anew the next time; until then it stays in its lane.
#[tokio::test]
async fn a_copied_disk_is_measured_again() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let mut l = state();
    let copy = |r: &Rig| r.copies(&item).last().unwrap().record.clone();
    assert_eq!(copied(&round(&r, &mut l).await), ["p"]);
    assert_eq!(l.state.size(&item), None);
    // Due again, and big by now.
    let bad = copy(&r);
    r.store
        .record_copy_verdict(&bad.name, &bad.version_id, false, now_unix())
        .unwrap();
    l.state.shared.limits.small = 1;
    assert!(round(&r, &mut l).await.done.is_empty());
    assert_eq!(l.state.size(&item), Some(Size::Large));
}

/// A failure is a matter of its own lane: neither the other's debts nor its sleep hang on it.
#[tokio::test]
async fn a_failure_counts_in_its_own_lane() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let state = state().state;
    state.sizes.borrow_mut().insert(item, Size::Large);
    state.failed(item, Duration::ZERO);
    assert!(state.any_failed(Size::Large) && !state.any_failed(Size::Small));
    assert!(state.next_retry(Size::Large) <= FIRST_RETRY);
    assert_eq!(state.next_retry(Size::Small), Duration::MAX);
}

/// Turned off during its copy, a disk's retire note waited for that: the copies lane is told.
#[tokio::test]
async fn a_copy_called_off_lets_its_retire_note_go() {
    let r = rig().await;
    let (p, _) = r.project("p", "t");
    let store = r.store.clone();
    let hook = move |_: &str| Rig::turn_off(&store, &p);
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let report = round(&r, &mut state()).await;
    let off = Outcome::Skipped(Skip::Off);
    assert_eq!(report.done, [("p".to_string(), off)]);
    let told = r.worker.copies_wanted.notified();
    timeout(Duration::ZERO, told).await.expect("nobody is told");
}

/// A snapshot in the way: nobody's turn is used, and nothing counts as failed.
#[tokio::test]
async fn another_snapshot_makes_everybody_wait() {
    let r = rig().await;
    r.project("a1", "a");
    r.project("b1", "b");
    r.devices.said().occupied = true;
    let mut state = state();
    let report = round(&r, &mut state).await;
    assert_eq!(report.in_the_way.as_deref(), Some("another"));
    assert!(report.done.is_empty() && report.failed.is_empty());
    assert!(state.state.waits.borrow().is_empty() && r.log().is_empty());
    r.devices.said().occupied = false;
    assert_eq!(copied(&round(&r, &mut state).await), ["a1", "b1"]);
}

/// One that comes between the round's look and the copy's own is named like one that was there.
#[tokio::test]
async fn a_snapshot_that_comes_during_a_turn_is_named_too() {
    let r = rig().await;
    r.project("a1", "a");
    let (looked, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *r.devices.hold_look.lock().unwrap() = Some((looked.clone(), go_on.clone()));
    let comes = async {
        looked.notified().await;
        r.devices.said().occupied = true;
        go_on.notify_one();
    };
    let mut state = state();
    let (report, ()) = tokio::join!(round(&r, &mut state), comes);
    let occupied = Outcome::Skipped(Skip::Occupied);
    assert_eq!(report.done, [("a1".to_string(), occupied)]);
    assert_eq!(report.in_the_way.as_deref(), Some("another"));
}

/// A snapshot that stays in the way is said every hour, not at once, and no more once it is gone.
#[test]
fn what_stops_every_copy_is_said_every_hour() {
    let (state, start) = (DiskState::default(), Instant::now());
    let minutes = |n: u64| Duration::from_secs(60 * n);
    let mut said = Vec::new();
    for n in 0..=130 {
        said.extend(state.stuck_for(true, start + minutes(n)));
    }
    assert_eq!(said, [minutes(60), minutes(120)]);
    assert_eq!(state.stuck_for(false, start + minutes(200)), None);
    assert_eq!(state.stuck_for(true, start + minutes(201)), None);
    assert_eq!(state.stuck_for(true, start + minutes(260)), None);
    let said = state.stuck_for(true, start + minutes(261));
    assert_eq!(said, Some(minutes(60)));
}

/// The control store is asked for once a round, and not for one that copied nothing.
#[tokio::test]
async fn a_round_asks_for_the_control_store_once() {
    let r = rig().await;
    r.project("a1", "a");
    r.project("b1", "b");
    r.devices.said().broken.insert("b1".into());
    let asked = Arc::new(AtomicUsize::new(0));
    let mut state = state();
    let count = async {
        loop {
            r.worker.copies_wanted.notified().await;
            asked.fetch_add(1, Ordering::SeqCst);
        }
    };
    let rounds = async {
        r.project("c1", "c");
        // The second has nothing but a failure.
        for (copies, failures) in [(2, 1), (0, 1)] {
            waited(&mut state);
            let report = round(&r, &mut state).await;
            assert_eq!(
                (copied(&report).len(), report.failed.len()),
                (copies, failures)
            );
            sleep(Duration::from_millis(50)).await;
            assert_eq!(asked.load(Ordering::SeqCst), 1);
        }
    };
    tokio::select! {
        () = count => unreachable!(),
        () = rounds => {}
    }
}

/// The server going down ends the round, not only the copy.
#[tokio::test]
async fn a_server_going_down_begins_no_other_copy() {
    let r = rig().await;
    r.project("a1", "a");
    r.project("b1", "b");
    r.devices.said().refuse.push_back(NotFrozen::Stopping);
    let report = round(&r, &mut state()).await;
    assert_eq!(report.done.len(), 1);
    assert_eq!(r.log(), ["freeze a1 0"]);
}

/// The lane waits for the devices, however late they come, and copies what is due then. Not
/// offered, it never begins, and says so to who hands them over.
#[tokio::test]
async fn the_lane_begins_with_the_devices_and_only_if_offered() {
    for offered in [true, false] {
        let mut r = rig().await;
        let (_, item) = r.project("p", "t");
        r.worker.setup.offer_disk_backups = offered;
        r.worker.tick = Duration::from_millis(50);
        let (devices, source) = (r.devices(), r.worker.disk_source.clone());
        let looked = Arc::new(AtomicUsize::new(0));
        let counted = looked.clone();
        let hook = move |_: &str| {
            counted.fetch_add(1, Ordering::SeqCst);
        };
        *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
        let test = async {
            sleep(Duration::from_millis(200)).await;
            assert_eq!(looked.load(Ordering::SeqCst), 0, "copied without devices");
            source.set(devices);
            let end = Instant::now() + Duration::from_secs(if offered { 20 } else { 1 });
            // Its control store goes by the copies lane, which it wakes.
            while Instant::now() < end && (r.copies(&item).is_empty() || r.worker.dirty.get()) {
                sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            () = r.worker.run() => unreachable!(),
            () = test => {}
        }
        assert_eq!(r.copies(&item).len(), usize::from(offered));
        assert_eq!(looked.load(Ordering::SeqCst), usize::from(offered));
    }
}

/// How the last try at `item`'s copy ended, `None` before the first.
fn last_try(r: &Rig, item: &ItemId) -> Option<Option<DiskCopyFailure>> {
    let row = r.store.get_backup_item(item).unwrap().unwrap();
    row.last_attempt.map(|a| a.failed)
}

/// What went wrong is told in the fixed words, and a later copy clears it.
#[tokio::test]
async fn the_owner_is_told_how_the_last_try_ended() {
    use DiskCopyFailure::{InUse, NoAnswer, Other, Unreadable, Unsent};
    let r = rig().await;
    let (_, item) = r.project("a1", "a");
    let mut state = state();
    let held = |_| NotFrozen::Briefly(anyhow!("/dev/loop7 is held by another's"));
    r.devices.said().refuse.extend((0..3).map(held));
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(InUse)));
    let busy = NotFrozen::InUse(anyhow!("a deploy"));
    r.devices.said().refuse.push_back(busy);
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(InUse)));
    let failed = NotFrozen::Failed(anyhow!("no"));
    r.devices.said().refuse.push_back(failed);
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(Other)));
    r.devices.said().hangs = true;
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(NoAnswer)));
    r.devices.said().hangs = false;
    // The frozen view ends under its reader: by itself, or as the snapshot was given up.
    let view = r.devices.dir.join("a1.view");
    let cut = move |_: &str| {
        let view = std::fs::File::options().write(true).open(&view);
        view.unwrap().set_len(0).unwrap();
    };
    *r.devices.on_chunk.lock().unwrap() = Some(Arc::new(cut));
    for (not_exact, told) in [(true, Other), (false, Unreadable)] {
        r.devices.said().not_exact = not_exact;
        waited(&mut state);
        round(&r, &mut state).await;
        assert_eq!(last_try(&r, &item), Some(Some(told)));
    }
    *r.devices.on_chunk.lock().unwrap() = None;
    // Nothing to copy is no try, and leaves what was said.
    r.devices.said().refuse.push_back(NotFrozen::NoDisk);
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(Unreadable)));
    let s3 = r.s3.state.clone();
    let refuse = move |_: &str| s3.lock().unwrap().refuse_puts = true;
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(refuse));
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(Unsent)));
    r.s3.state().refuse_puts = false;
    // The disk is read, and the sealed file may not be written.
    let work = r.worker.setup.work_dir.clone();
    let mode = |m| std::fs::set_permissions(&work, std::fs::Permissions::from_mode(m)).unwrap();
    let dir = work.clone();
    let shut = move |_: &str| {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap()
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(shut));
    waited(&mut state);
    round(&r, &mut state).await;
    assert_eq!(last_try(&r, &item), Some(Some(Other)));
    mode(0o700);
    *r.devices.on_freeze.lock().unwrap() = None;
    waited(&mut state);
    assert_eq!(copied(&round(&r, &mut state).await), ["a1"]);
    assert_eq!(last_try(&r, &item), Some(None));
}

/// Put off because the day has no upload left, a copy is no try: what was said before stays.
#[tokio::test]
async fn a_copy_our_catalogue_refuses_is_told_and_one_put_off_is_not() {
    let r = rig().await;
    let (_, item) = r.project("a1", "a");
    let mut state = state();
    // The copy arrives, and our own catalogue refuses it.
    let store = r.store.clone();
    let noted = move |_: &str| store.set_backup_item_noted(&item, true).unwrap();
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(noted));
    for _ in 0..DISK_COPIES_PER_DAY {
        round(&r, &mut state).await;
        assert_eq!(last_try(&r, &item), Some(Some(DiskCopyFailure::Other)));
        waited(&mut state);
    }
    r.store.set_backup_item_noted(&item, false).unwrap();
    *r.devices.on_freeze.lock().unwrap() = None;
    let put_off = ("a1".to_string(), Outcome::Skipped(Skip::Allowance));
    assert_eq!(round(&r, &mut state).await.done, [put_off]);
    assert_eq!(last_try(&r, &item), Some(Some(DiskCopyFailure::Other)));
    // The log had it, and has it again a day later.
    let say = |at| state.state.to_say(item, Skip::Allowance, at).is_some();
    let now = Instant::now();
    assert!(!say(now) && say(now + SAY_PUT_OFF) && !say(now + SAY_PUT_OFF));
}

/// Turned off while it is frozen, the copy is called off: that is no failure.
#[tokio::test]
async fn a_copy_called_off_is_no_try() {
    let r = rig().await;
    let (p, item) = r.project("a1", "a");
    let store = r.store.clone();
    let hook = move |_: &str| Rig::turn_off(&store, &p);
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let report = round(&r, &mut state()).await;
    assert_eq!(
        report.done,
        [("a1".to_string(), Outcome::Skipped(Skip::Off))]
    );
    assert_eq!(last_try(&r, &item), None);
}

#[test]
fn an_error_is_told_by_what_ended_it_or_where() {
    use DiskCopyFailure::*;
    let at = |stage: Stage| why(&anyhow!("/var/x: secret").context(stage));
    // Before the disk was asked for a byte, or by none of its errors.
    assert_eq!(at(Stage::Read), Other);
    assert_eq!(at(Stage::Send), Unsent);
    assert_eq!(at(Stage::Held), InUse);
    assert_eq!((at(Stage::Freeze), at(Stage::Exact)), (Other, Other));
    let area = SubstrateError::Io(std::io::ErrorKind::StorageFull.into());
    let area = anyhow::Error::new(area).context("its devices stay");
    assert_eq!(why(&area.context(Stage::Freeze)), NoRoom);
    assert_eq!(why(&anyhow!("the store")), Other);
    for (ended, want) in [
        (Ended::TooBig, TooBig),
        (Ended::TooLong, TooSlow),
        (Ended::NoRoom, NoRoom),
        (Ended::Unsure, Other),
    ] {
        let e = anyhow::Error::new(ended).context("details");
        assert_eq!(why(&e.context(Stage::Read)), want);
    }
    assert_eq!(why(&Ended::Unwritten.into()), Other);
    let slow = || anyhow::Error::from(crate::offsite::disk_answers::SlowAnswer);
    assert_eq!(why(&slow().context("x").context(Stage::Freeze)), SlowAnswer);
    assert_eq!(why(&slow().context(Stage::Exact)), SlowAnswer);
    // Sealing reads the disk and writes our file: whose failure it was is told apart.
    use jkbase_backup::Error as Sealing;
    use std::io::{Error as Io, ErrorKind};
    let of = |e: Sealing| why(&anyhow::Error::new(e).context(Stage::Read));
    let full = || Io::from(ErrorKind::StorageFull);
    let quota = Io::from(ErrorKind::QuotaExceeded);
    assert_eq!(of(Sealing::Io(full())), NoRoom);
    assert_eq!(of(Sealing::Seal(SealError::Io(quota))), NoRoom);
    assert_eq!(
        of(Sealing::Io(Io::from(ErrorKind::PermissionDenied))),
        Other
    );
    assert_eq!(of(Sealing::Source(full())), Unreadable);
}
