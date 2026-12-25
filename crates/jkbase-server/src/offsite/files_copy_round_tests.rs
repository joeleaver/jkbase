//! Index copies across rounds: the per-project time budget and the resume, the round's limit
//! and where the next starts, a delete's drain mid-copy, the per-item and per-tenant caps, and
//! the backoff after a failure, and copies dated in the future. Each project has a tenant of its own unless a test says so;
//! one tenant's many are `files_copy_fair_tests`'. The rig is `files_copy_tests`'.

use super::tests::{CopyRig, backdated, copy_rig, ids};
use super::*;
use crate::offsite::files_send::tests::{PROJECT, TENANT, with_held_put};
use futures_util::FutureExt;
use jkbase_backup::names::{OBJECTS, RECORDS};
use jkbase_control::store::SentObject;
use std::sync::Arc;

const OTHER: &str = "proj2";

/// Project `id` of a tenant of its own, which sorts after the rig's as `id` does after
/// [`PROJECT`], with an object store and no data key.
async fn project(c: &CopyRig, id: &str) -> ObjectStore {
    project_of(c, id, &format!("tenant-{id}")).await
}

pub(super) async fn project_of(c: &CopyRig, id: &str, tenant: &str) -> ObjectStore {
    c.r.project(id, tenant).await
}

/// Project `id` with `keys` sent off-host under its confirmed data key, ready to copy.
async fn sent_project(c: &mut CopyRig, id: &str, keys: &[&str]) {
    sent_project_of(c, id, &format!("tenant-{id}"), keys).await;
}

pub(super) async fn sent_project_of(c: &mut CopyRig, id: &str, tenant: &str, keys: &[&str]) {
    let store = project_of(c, id, tenant).await;
    for k in keys {
        store
            .put_object_with("bkt", k, k.as_bytes(), Default::default())
            .await
            .unwrap();
    }
    drop(store);
    let generation = c.r.control.project_generation(id).unwrap().unwrap();
    let k = &c.r.keys;
    c.r.control
        .ensure_project_data_key(id, &generation, &k.host_key, &k.recovery)
        .unwrap();
    let pending = c.r.control.pending_project_data_keys().unwrap();
    c.r.control.confirm_project_data_keys(&pending).unwrap();
    c.r.round().await;
}

/// Index copies in `id`'s catalogue.
pub(super) fn copies_of(c: &CopyRig, id: &str) -> usize {
    let items = c.r.control.list_backup_items(id).unwrap();
    let copies = |(item, _): &(ItemId, _)| c.r.control.list_backup_copies(item).unwrap().len();
    items.iter().map(copies).sum()
}

/// Every file a paused copy keeps in the work dir can be opened, which redb refuses while
/// anyone has it open: the wait between turns holds no database, so no page cache.
fn assert_no_database_open(c: &CopyRig, want: usize) {
    let mut files = 0;
    for f in std::fs::read_dir(&c.work).unwrap() {
        let path = f.unwrap().path();
        jkbase_objectstore::PartsByFile::open(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        files += 1;
    }
    assert_eq!(files, want, "the staged index, then its sorted parts too");
}

/// A copy with no time to spare stops after each step and carries on next turn from where
/// it stopped: every part checked once, every list sent once, then one record. Nothing is
/// left under way, or in the work dir.
#[tokio::test]
async fn a_copy_over_its_budget_carries_on_next_round() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d", "e"]).await;
    c.budget = Duration::ZERO;
    c.page = 1;
    let puts = c.r.s3.state().puts;
    let mut state = CopyState::default();
    let mut paused = 0;
    let outcome = loop {
        match c.turn(&mut state).await.unwrap() {
            Outcome::Paused => {
                paused += 1;
                assert_eq!(state.under_way(), 1);
                assert!(c.copies().is_empty() && c.records().is_empty());
                assert_no_database_open(&c, paused.min(2));
            }
            o => break o,
        }
        assert!(paused < 20, "never finishes");
    };
    assert_eq!(outcome, Outcome::Copied(CopySchedule::Nightly));
    let steps = "snapshot, sort, 5 pages and the empty one, index, then the end";
    assert_eq!(paused, 9, "a step a turn: {steps}");
    assert_eq!(state.under_way(), 0);
    c.assert_work_dir_empty();
    assert_eq!(
        c.r.s3.state().puts,
        puts + 3 + 2,
        "three lists, the index and the record, each once"
    );
    let rec = c.record(&c.r.s3, &c.copies()[0]).await;
    let (_, entries) = c.lists(&rec).await;
    assert_eq!(entries.len(), 5);
    assert_eq!(ids(&entries), c.live_part_ids().await);
}

/// A round past its limit stops after the turn it is on, and the next starts after it,
/// a copy under way or not.
#[tokio::test]
async fn a_round_stops_at_its_limit_and_the_next_resumes() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    project(&c, OTHER).await;
    c.round_wall = Duration::ZERO;
    let mut state = CopyState::default();
    let r = c.copy_round(&mut state).await;
    assert_eq!((r.nightly, r.keys_pending), (1, false), "{PROJECT} only");
    let r = c.copy_round(&mut state).await;
    assert_eq!((r.nightly, r.keys_pending), (0, true), "then {OTHER}");
    let r = c.copy_round(&mut state).await;
    assert_eq!(r, CopyRoundReport::default(), "{PROJECT} again: not due");

    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    project(&c, OTHER).await;
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
    let mut state = CopyState::default();
    assert_eq!(c.copy_round(&mut state).await.paused, 1);
    for _ in 0..2 {
        let r = c.copy_round(&mut state).await;
        assert_eq!((r.paused, r.keys_pending), (0, true), "{OTHER}'s turn");
        let r = c.copy_round(&mut state).await;
        assert_eq!((r.paused, r.keys_pending), (1, false), "{PROJECT}'s again");
    }
}

/// However many big copies are under way, every project gets a turn within one time round, a
/// round taking one turn here; and every big one finishes.
#[tokio::test]
async fn big_copies_delay_nobody_and_still_finish() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    sent_project(&mut c, "proj2", &["a", "b", "c", "d", "e", "f"]).await;
    sent_project(&mut c, "proj3", &["a"]).await;
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
    let all = [PROJECT, "proj2", "proj3"];
    let mut state = CopyState::default();
    for round in 0..3 * 11 {
        let turn = all[round % 3];
        let (before, copies) = (state.under_way(), copies_of(&c, turn));
        let r = c.copy_round(&mut state).await;
        if round < 3 {
            assert_eq!((r.paused, state.under_way()), (1, before + 1), "{turn}");
        }
        if r.nightly == 1 {
            assert_eq!(copies_of(&c, turn), copies + 1, "round {round} is {turn}'s");
        }
    }
    assert_eq!(all.map(|p| copies_of(&c, p)), [1, 1, 1]);
    assert_eq!(state.under_way(), 0);
}

/// With every place to wait half done taken, one more big copy queues for one, taking no turn
/// from anyone else meanwhile; it gets the place once free, and finishes.
#[tokio::test]
async fn copies_waiting_half_done_are_bounded_and_the_rest_queue() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    sent_project(&mut c, "proj2", &["a", "b", "c", "d"]).await;
    project(&c, "proj3").await; // its key never confirmed: each turn it gets shows
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
    c.max_paused = 1;
    let mut state = CopyState::default();
    let (mut queued, mut since_third) = (0, 0);
    for _ in 0..45 {
        let r = c.copy_round(&mut state).await;
        assert!(state.under_way() <= 1);
        queued += r.queued;
        since_third = if r.keys_pending { 0 } else { since_third + 1 };
        assert!(since_third < 3, "proj3 waited more than one time round");
        if copies_of(&c, PROJECT) == 0 {
            assert_eq!(copies_of(&c, "proj2"), 0, "no place yet");
        }
    }
    assert_eq!(queued, 1, "asked once, then waited without a turn");
    assert_eq!([PROJECT, "proj2"].map(|p| copies_of(&c, p)), [1, 1]);
    assert!(state.turns.is_clear());
    c.assert_work_dir_empty();
}

/// A project deleted and registered again while its copy waits: the old incarnation's copy is
/// dropped, nothing of it is ever recorded, and the new one gets a copy of its own.
#[tokio::test]
async fn a_recreated_project_drops_the_old_ones_copy() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    (c.budget, c.page) = (Duration::ZERO, 1);
    let (old, old_gen) = (c.item(), c.r.inc().generation);
    let mut state = CopyState::default();
    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::Paused);
    assert_eq!(state.turns.job(PROJECT).unwrap().0.generation, old_gen);

    let row = c.r.control.tombstone_project(PROJECT).unwrap().unwrap();
    c.r.control.delete_project_data_key(PROJECT).unwrap();
    assert!(c.r.control.clear_project_tombstone(PROJECT).unwrap());
    c.r.control.create_project(&row).unwrap();
    c.r.confirm_key();
    let new_gen = c.r.inc().generation;
    assert_ne!(new_gen, old_gen);
    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::Paused);
    let job = &state.turns.job(PROJECT).unwrap().0;
    assert_eq!(job.generation, new_gen, "started again, not carried on");
    assert_eq!(job.item, c.item());
    while c.turn(&mut state).await.unwrap() == Outcome::Paused {}
    assert_eq!(c.copies().len(), 1);
    assert_ne!(c.item(), old);
    assert!(c.r.control.list_backup_copies(&old).unwrap().is_empty());
    let rec = c.record(&c.r.s3, &c.copies()[0]).await;
    assert_eq!(rec.item, c.item());
    c.assert_work_dir_empty();
}

/// A delete draining the project mid-copy ends it at once: no record, no row, no list
/// recorded, nothing under way, the work dir empty.
#[tokio::test]
async fn a_drain_ends_a_copy_under_way() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    c.r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let mut state = CopyState::default();
    let copy = c.turn(&mut state);
    let drain = async {
        arrived.notified().await;
        c.r.gates
            .drain(PROJECT, Duration::from_secs(30))
            .await
            .unwrap()
    };
    let (outcome, drained) = tokio::join!(copy, drain);
    release.notify_one();
    assert_eq!(outcome.unwrap(), Outcome::Skipped);
    assert_eq!(state.under_way(), 0);
    assert!(c.copies().is_empty() && c.records().is_empty());
    assert!(c.recorded_lists().await.is_empty());
    c.assert_work_dir_empty();
    drop(drained);
}

/// A turn whose new copy is reading the index ahead when `then` runs, and still is a moment after,
/// however fast the disk.
async fn turn_while_reading<T>(
    c: &CopyRig,
    state: &mut CopyState,
    then: impl Future<Output = T>,
) -> (Result<Outcome>, T) {
    let (begun, held) = c.r.store.hold_next_warm();
    let turn = async {
        let limit = c.budget + Duration::from_secs(60);
        let out = tokio::time::timeout(limit, c.turn(state)).await;
        begun.notify_one(); // if it never read, its outcome says so
        out.expect("the turn waited for the read")
    };
    let then = async {
        begun.notified().await;
        let out = then.await;
        // Time for a turn that ends in the read to do so before the read goes on.
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(held);
        out
    };
    tokio::join!(turn, then)
}

fn warmed(state: &CopyState) -> Option<u64> {
    state.turns.job(PROJECT).unwrap().0.warmed
}

/// The index is read ahead of a new copy's snapshot; with no time left only if the copy has a place
/// to wait in, and without one no read is begun.
#[tokio::test]
async fn the_index_is_read_before_the_snapshot_if_there_is_time() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    c.budget = Duration::from_secs(10);
    let mut state = CopyState::default();
    // Its first upload outlasts the turn, so the copy is there to be looked at.
    let outcome = with_held_put(&c.r.s3, 0, c.budget, c.turn(&mut state)).await;
    assert_eq!(outcome.unwrap(), Outcome::Paused);
    assert!(warmed(&state).is_some_and(|read| read > 0));

    c.budget = Duration::ZERO;
    let mut state = CopyState::default();
    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::Paused);
    assert!(warmed(&state).is_some_and(|read| read > 0));
    c.max_paused = 0;
    let (begun, held) = c.r.store.hold_next_warm();
    drop(held);
    let mut state = CopyState::default();
    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::NoPlace);
    assert!(begun.notified().now_or_never().is_none());
}

/// A turn that ends while the index is read: a copy with a place to wait in reads on to the end,
/// as the snapshot must wait for the read limit before it begins, and is then snapshotted; one
/// without queues for a place, with no snapshot made only to be dropped, and gets
/// its snapshot with the place.
#[tokio::test]
async fn a_turn_ending_in_the_read_makes_no_snapshot_without_a_place() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    let turn_ends = async |by| {
        tokio::time::pause();
        tokio::time::advance(by).await;
        tokio::time::resume();
    };
    let mut state = CopyState::default();
    let (outcome, ()) = turn_while_reading(&c, &mut state, turn_ends(c.budget)).await;
    assert_eq!(outcome.unwrap(), Outcome::Paused);
    assert!(warmed(&state).is_some_and(|read| read > 0));

    std::fs::remove_dir_all(&c.work).unwrap(); // a snapshot fails
    let mut state = CopyState::default();
    let places = std::mem::replace(&mut c.max_paused, 0);
    let (outcome, ()) = turn_while_reading(&c, &mut state, turn_ends(c.budget)).await;
    assert_eq!(outcome.unwrap(), Outcome::NoPlace);
    c.max_paused = places;
    let (outcome, ()) = turn_while_reading(&c, &mut state, turn_ends(c.budget)).await;
    assert!(outcome.is_err(), "snapshotted");
}

/// A delete that drains the project while the index is read ends the copy before its snapshot:
/// here one that would fail.
#[tokio::test]
async fn a_drain_before_the_snapshot_skips_it() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    std::fs::remove_dir_all(&c.work).unwrap();
    let mut state = CopyState::default();
    let drain = c.r.gates.drain(PROJECT, Duration::from_secs(30));
    let (outcome, drained) = turn_while_reading(&c, &mut state, drain).await;
    assert_eq!(outcome.unwrap(), Outcome::Skipped);
    drop(drained.unwrap());
    assert!(c.turn(&mut state).await.is_err(), "nowhere to put it");
}

/// A day's copies are capped per item, and per tenant at that many per live item: either
/// over, the turn is skipped with nothing sent.
#[tokio::test]
async fn todays_copies_are_capped_per_item_and_per_tenant() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    let item = c.item();
    for i in 0..FILES_COPIES_PER_DAY {
        backdated(&c, &item, &format!("r/{i}"), 60, CopySchedule::Hourly);
    }
    let names = c.r.names();
    assert_eq!(c.project_copy().await, Outcome::Skipped, "the item's cap");
    assert_eq!(c.r.names(), names);

    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    project_of(&c, OTHER, TENANT).await;
    let generation = c.r.control.project_generation(OTHER).unwrap().unwrap();
    let other =
        c.r.control
            .backup_item(OTHER, &generation, ItemKind::Files, FILES_ITEM)
            .unwrap();
    // Two live items: the tenant may send twice the cap, all of it spent on the other one.
    for i in 0..2 * FILES_COPIES_PER_DAY {
        backdated(&c, &other, &format!("r/{i}"), 60, CopySchedule::Hourly);
    }
    let names = c.r.names();
    assert_eq!(c.project_copy().await, Outcome::Skipped, "the tenant's cap");
    assert_eq!(c.r.names(), names);
}

/// A failed copy backs off: the next round doesn't try it, and once the wait is over it is
/// tried and succeeds, which clears it. A lost part is counted in the round's report.
#[tokio::test]
async fn a_failed_copy_backs_off() {
    assert_eq!(backoff(1), Duration::from_secs(600));
    assert_eq!(backoff(2), Duration::from_secs(1200));
    assert_eq!(backoff(30), Duration::from_secs(6 * 3600));

    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b"]).await;
    let part = c.live_part_ids().await.into_iter().next().unwrap();
    c.r.s3.state().objects.remove(&format!("{OBJECTS}{part}"));
    let mut state = CopyState::default();
    let r = c.copy_round(&mut state).await;
    assert_eq!((r.failed, r.lost_parts, r.nightly), (1, 1, 0));
    c.r.round().await; // sends the lost part again
    let lists = c.r.s3.state().lists;
    assert_eq!(c.copy_round(&mut state).await, CopyRoundReport::default());
    assert_eq!(c.r.s3.state().lists, lists, "not tried while backing off");

    state.failures.get_mut(PROJECT).unwrap().1 = Instant::now();
    let r = c.copy_round(&mut state).await;
    assert_eq!((r.failed, r.nightly), (0, 1));
    assert!(state.failures.is_empty());
    assert_eq!(CopyRig::bucket_names(&c.r.s3, RECORDS).len(), 1);
}

/// A copy dated a month ahead, by a clock since set right, puts off neither the next nightly
/// copy nor the next hourly one; the next nightly copy does, dated ahead or not.
#[tokio::test]
async fn a_copy_dated_in_the_future_puts_off_no_other() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    let item = c.item();
    let ahead = |name: &str, schedule| {
        let sent = SentObject {
            name: name.into(),
            version_id: "v".into(),
        };
        let taken = now_unix() + 30 * 24 * 3600;
        c.r.control
            .record_files_copy(&item, sent, taken, 1, schedule, None)
            .unwrap();
    };
    let due_now = async || due(c.ctx(), &c.r.store, &item).await.unwrap();
    ahead("r/n+", CopySchedule::Nightly);
    assert_eq!(due_now().await, Some(CopySchedule::Nightly));
    backdated(&c, &item, "r/n", 2 * 3600, CopySchedule::Nightly);
    ahead("r/h+", CopySchedule::Hourly);
    assert_eq!(due_now().await, Some(CopySchedule::Hourly));
    backdated(&c, &item, "r/h", 0, CopySchedule::Hourly);
    assert_eq!(due_now().await, None);
}
