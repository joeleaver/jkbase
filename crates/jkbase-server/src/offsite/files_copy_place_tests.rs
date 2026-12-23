//! The places copies wait half done in: given up when overdue, used by whoever waits, taken up
//! before its owner's other projects yet not instead of them; and turns that ran over paid for.
//! The rig is `files_copy_tests`'.

use super::round_tests::{copies_of, project_of, sent_project_of};
use super::tests::{CopyRig, copy_rig};
use super::*;
use crate::offsite::files_send::tests::{PROJECT, TENANT, with_held_put};
use crate::offsite::late_copies::{LATE_AFTER_SECS, late_copies};
use jkbase_common::backup::OutOfTime;
use std::path::PathBuf;

/// Sorts before the rig's tenant.
const HOSTILE: &str = "a-hostile";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn owner(tenant: &str) -> Owner {
    Owner::Tenant(tenant.into())
}

/// One turn a round, one step a turn, one place.
fn one_place_a_step_a_round(c: &mut CopyRig) {
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
    c.max_paused = 1;
}

fn work_files(c: &CopyRig) -> Vec<PathBuf> {
    let files = std::fs::read_dir(&c.work).unwrap();
    files.map(|f| f.unwrap().path()).collect()
}

/// As if `pid`'s copy under way had started `age` ago.
fn age(state: &mut CopyState, pid: &str, age: Duration) {
    state.turns.job_mut(pid).unwrap().1 = Instant::now().checked_sub(age).unwrap();
}

#[test]
fn a_nightly_copy_has_a_day_and_an_hourly_one_six_hours() {
    assert_eq!(max_age(CopySchedule::Nightly), DAY);
    assert_eq!(max_age(CopySchedule::Hourly), DAY / 4);
}

/// An overdue copy is gone before a round's first turn, though that is another owner's: that
/// one gets its place in this very turn, and its staged files are off the disk.
#[tokio::test]
async fn an_overdue_copy_is_dropped_before_the_first_turn() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    sent_project_of(&mut c, "a1", HOSTILE, &["a", "b"]).await;
    one_place_a_step_a_round(&mut c);
    let mut state = CopyState::default();
    for _ in 0..3 {
        c.copy_round(&mut state).await; // a1, the other, a1 again
    }
    let staged = work_files(&c);
    assert_eq!(staged.len(), 2, "the index and its sorted parts");
    age(&mut state, "a1", DAY - Duration::from_secs(600));
    c.copy_round(&mut state).await;
    assert!(state.turns.job("a1").is_some(), "in time yet");
    c.copy_round(&mut state).await; // a1's turn: the other's is next

    age(&mut state, "a1", DAY);
    assert_eq!(c.copy_round(&mut state).await.paused, 1);
    assert!(state.turns.job("a1").is_none());
    assert!(state.turns.job(PROJECT).is_some(), "in its place");
    assert!(staged.iter().all(|f| !f.exists()), "{staged:?}");
    // Told apart from one merely late, until it is finished.
    let late = |id: &str| {
        let now = now_unix() + LATE_AFTER_SECS;
        let mut late = late_copies(&c.r.control, now).unwrap();
        late.retain(|l| l.project_id == id);
        late.remove(0)
    };
    let dropped = late("a1");
    assert_eq!(
        dropped.out_of_time,
        Some(OutOfTime {
            copies: 1,
            files: 2
        })
    );
    let said = dropped.message();
    assert!(said.contains("1 begun didn't finish") && said.contains("2 files"));
    let merely = late(PROJECT);
    assert_eq!(merely.out_of_time, None);
    assert!(!merely.message().contains("begun"));
    for _ in 0..60 {
        c.copy_round(&mut state).await;
    }
    assert_eq!([PROJECT, "a1"].map(|p| copies_of(&c, p)), [1, 1]);
    assert_eq!(late("a1").out_of_time, None, "finished since");
    assert!(state.turns.is_clear());
    c.assert_work_dir_empty();
}

/// A copy that goes overdue while another owner's turn runs is dropped before the next, and its
/// place used in the same round, by an owner that had been passed over for want of one.
#[tokio::test]
async fn a_place_freed_between_turns_is_used_in_the_same_round() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    sent_project_of(&mut c, "a1", HOSTILE, &["a", "b"]).await;
    let (wall, budget) = (c.round_wall, Duration::from_secs(5));
    one_place_a_step_a_round(&mut c);
    let mut state = CopyState::default();
    for _ in 0..3 {
        c.copy_round(&mut state).await;
    }
    assert!(state.turns.waits(&owner(TENANT), PROJECT, 1));
    let staged = work_files(&c);
    sent_project_of(&mut c, "z1", "z-other", &["a"]).await;

    // The waiting one is passed over, z1's upload outlasts its turn, and a1's copy its day.
    (c.round_wall, c.budget) = (wall, budget);
    age(&mut state, "a1", DAY - Duration::from_secs(4));
    let r = with_held_put(&c.r.s3, 0, budget, c.copy_round(&mut state)).await;
    assert!(staged.iter().all(|f| !f.exists()), "{staged:?}");
    assert_eq!((r.nightly, r.queued, r.failed), (3, 1, 0));
    // a1 was dropped, not carried on: it was copied afresh, after the one that waited.
    let taken = |id: &str| {
        let items = c.r.control.list_backup_items(id).unwrap();
        let copies = c.r.control.list_backup_copies(&items[0].0).unwrap();
        copies[0].taken_unix
    };
    assert!(taken("a1") >= taken(PROJECT));
    assert!(state.turns.is_clear());
    c.assert_work_dir_empty();
}

/// Rounds until the rig's project is copied, a hostile tenant's big one holding the only place
/// first, each tenant having `more` projects that take a turn every time (a key to confirm).
async fn rounds_with(more: usize) -> usize {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b"]).await;
    sent_project_of(&mut c, "a", HOSTILE, &["a", "b"]).await;
    for i in 0..more {
        for tenant in [HOSTILE, TENANT] {
            drop(project_of(&c, &format!("z{i}-{tenant}"), tenant).await);
        }
    }
    one_place_a_step_a_round(&mut c);
    let mut state = CopyState::default();
    for round in 1..=100 {
        c.copy_round(&mut state).await;
        if copies_of(&c, PROJECT) == 1 {
            return round;
        }
    }
    panic!("not copied in 100 rounds beside {more} more projects each");
}

/// How many projects its own owner or the one ahead of it has makes no difference to a big
/// copy, but that one more turn in two is theirs.
#[tokio::test]
async fn a_big_copy_waits_the_same_whatever_anyones_number_of_projects() {
    let few = rounds_with(5).await;
    assert!(rounds_with(0).await <= few);
    // Two owners, a turn in two each; two copies of seven steps; one to find it big, one spare.
    assert!(few <= 2 * 2 * (2 * 7 + 2), "{few} rounds");
    assert_eq!(rounds_with(40).await, few);
}

/// While its big copy holds a place, an owner's other projects get every other turn, those
/// before it in id order and those after.
#[tokio::test]
async fn a_held_place_leaves_every_other_turn_to_its_owners_others() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b", "c", "d", "e", "f"]).await;
    let (before, after) = (format!("0-{PROJECT}"), format!("{PROJECT}-z"));
    one_place_a_step_a_round(&mut c);
    let mut state = CopyState::default();
    assert_eq!(c.copy_round(&mut state).await.paused, 1);
    for id in [&before, &after] {
        drop(project_of(&c, id, TENANT).await);
    }
    let mut turns = Vec::new();
    for _ in 0..8 {
        let r = c.copy_round(&mut state).await;
        turns.push((r.paused, r.keys_pending));
    }
    let (big, small) = ((1, false), (0, true));
    assert_eq!(turns, [big, small].repeat(4));
    // A project's key is made in its first turn.
    let pending = c.r.control.pending_project_data_keys().unwrap();
    assert_eq!(pending.len(), 2, "both had one");
}

/// A free place isn't kept for a project that is backing off, nor for one no longer due: the
/// next owner takes it in the same round.
#[tokio::test]
async fn a_place_is_not_kept_for_a_project_that_cannot_use_it() {
    for backing_off in [true, false] {
        let mut c = copy_rig(false).await;
        c.put_sent(&["a"]).await;
        drop(project_of(&c, "a1", HOSTILE).await); // no key yet: nothing to copy
        one_place_a_step_a_round(&mut c);
        let mut state = CopyState::default();
        state.turns.want_place(&owner(HOSTILE), "a1");
        state.turns.want_place(&owner(TENANT), PROJECT);
        if backing_off {
            state.failed("a1", &anyhow::anyhow!("no"));
        } else {
            assert!(c.copy_round(&mut state).await.keys_pending);
        }
        assert_eq!(c.copy_round(&mut state).await.paused, 1);
        assert!(state.turns.job(PROJECT).is_some());
        assert!(!state.turns.waits(&owner(HOSTILE), "a1", 1), "not queued");
    }
}

/// A turn that ran several budgets over is paid for: its owner sits out as many turns while
/// another has work, and then carries on.
#[tokio::test]
async fn an_owner_whose_turn_ran_over_sits_out_the_next() {
    let mut c = copy_rig(false).await;
    c.r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    sent_project_of(&mut c, "a1", HOSTILE, &["a"]).await;
    drop(project_of(&c, "z1", "z-other").await); // a turn every time: a key to confirm
    (c.round_wall, c.budget) = (Duration::ZERO, Duration::from_secs(10));
    let mut state = CopyState::default();
    let round = c.copy_round(&mut state);
    with_held_put(&c.r.s3, 0, 6 * c.budget, round).await;
    assert!(state.turns.job("a1").is_some(), "a1's turn, held up");

    // Six budgets, so five turns to sit out.
    c.budget = COPY_BUDGET;
    for turn in 0..5 {
        let r = c.copy_round(&mut state).await;
        assert_eq!((r.nightly, r.keys_pending), (0, true), "z1's turn {turn}");
    }
    let mut rounds = 0;
    while copies_of(&c, "a1") == 0 {
        rounds += 1;
        assert!(rounds < 200, "never forgiven");
        c.copy_round(&mut state).await;
    }
}

/// A turn that ran over with nobody left waiting is forgiven: the next round, others with work
/// again, its owner sits nothing out.
#[tokio::test]
async fn a_turn_that_ran_over_is_forgiven_once_nobody_has_work() {
    let mut c = copy_rig(false).await;
    c.r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    sent_project_of(&mut c, "a1", HOSTILE, &["a"]).await;
    c.budget = Duration::from_secs(10);
    let mut state = CopyState::default();
    // The record, past the list and the index: the copy ends in the turn it holds up, so the
    // round ends with that turn unpaid.
    let round = c.copy_round(&mut state);
    let r = with_held_put(&c.r.s3, 2, 6 * c.budget, round).await;
    assert_eq!((r.nightly, r.paused), (1, 0));

    sent_project_of(&mut c, "a2", HOSTILE, &["a"]).await;
    drop(project_of(&c, "z1", "z-other").await); // a turn every time: a key to confirm
    (c.round_wall, c.budget) = (Duration::ZERO, COPY_BUDGET);
    assert!(c.copy_round(&mut state).await.keys_pending, "z1's turn");
    assert_eq!(c.copy_round(&mut state).await.nightly, 1, "a2's");
}
