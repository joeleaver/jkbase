//! One tenant's many or big projects against everyone else's copies, and what becomes of a
//! copy under way or queued when its project goes. A round is one turn, and a turn one step
//! of a copy, so rounds count turns. The rig is `files_copy_tests`'.

use super::round_tests::{copies_of, project_of, sent_project_of};
use super::tests::{CopyRig, copy_rig};
use super::*;
use crate::offsite::files_send::tests::{PROJECT, TENANT};
use jkbase_backup::names::OBJECTS;
use std::sync::Arc;

/// Sorts before every other tenant: it gets the first turn, the worst case for the rest.
const HOSTILE: &str = "a-hostile";

/// Turns a copy of `parts` parts takes at a step each: snapshot, sort, a page a part and the
/// empty one, the index, the end.
fn steps(parts: usize) -> usize {
    parts + 5
}

fn one_step_a_round(c: &mut CopyRig) {
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
}

/// Rounds until the big project and the small one, each its own tenant's, are copied, beside
/// a hostile tenant with `many` projects as big as the big one.
async fn rounds_beside(many: usize) -> (usize, usize) {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    sent_project_of(&mut c, "small", "tenant-small", &["a"]).await;
    for i in 0..many {
        let id = format!("a{i}");
        sent_project_of(&mut c, &id, HOSTILE, &["a", "b", "c", "d"]).await;
    }
    one_step_a_round(&mut c);
    c.max_paused = 3; // a place an owner, as the small one needs one too at a step a turn
    let (mut big, mut small) = (0, 0);
    let mut state = CopyState::default();
    for round in 1..=200 {
        c.copy_round(&mut state).await;
        assert!(state.under_way() <= 3);
        for (id, done) in [(PROJECT, &mut big), ("small", &mut small)] {
            if *done == 0 && copies_of(&c, id) == 1 {
                *done = round;
            }
        }
        if big > 0 && small > 0 {
            break;
        }
    }
    (big, small)
}

/// However many big projects a tenant has, another's waits one turn of it for each of its own:
/// the big one and the small one alike.
#[tokio::test]
async fn a_tenants_many_big_projects_delay_others_by_one_share() {
    let (big, small) = rounds_beside(1).await;
    assert!((1..=3 * steps(4)).contains(&big), "big waited {big} rounds");
    assert!(
        (1..=3 * steps(1)).contains(&small),
        "small waited {small} rounds"
    );
    assert_eq!(rounds_beside(7).await, (big, small));
}

/// With one place for all, a hostile tenant that holds it and wants it for five more projects
/// gives it up when its copy ends: the other tenant's waits for that one, not for all six,
/// and every one is copied in the end.
#[tokio::test]
async fn a_place_goes_to_the_next_owner_not_the_next_project() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b"]).await;
    let hostile: Vec<String> = (0..6).map(|i| format!("a{i}")).collect();
    for id in &hostile {
        sent_project_of(&mut c, id, HOSTILE, &["a", "b"]).await;
    }
    one_step_a_round(&mut c);
    c.max_paused = 1;
    let mut state = CopyState::default();
    let copied = |c: &CopyRig| hostile.iter().map(|id| copies_of(c, id)).sum::<usize>();
    let mut ahead = None;
    for _ in 0..400 {
        c.copy_round(&mut state).await;
        assert!(state.under_way() <= 1);
        if ahead.is_none() && copies_of(&c, PROJECT) == 1 {
            ahead = Some(copied(&c));
        }
        if copied(&c) == 6 && ahead.is_some() {
            break;
        }
    }
    assert_eq!(ahead, Some(1), "hostile copies before the other tenant's");
    assert_eq!(copied(&c), 6);
    assert!(state.turns.is_clear());
    c.assert_work_dir_empty();
}

/// A round doesn't end while there is work and time: a copy that outlasts its turn is carried
/// on in the same round once everyone else had theirs.
#[tokio::test]
async fn a_round_goes_round_until_nobody_has_work() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    sent_project_of(&mut c, "small", "tenant-small", &["a"]).await;
    (c.budget, c.page) = (Duration::ZERO, 1);
    let mut state = CopyState::default();
    let r = c.copy_round(&mut state).await;
    assert_eq!((r.nightly, r.failed), (2, 0));
    assert_eq!(r.paused as usize, steps(4) + steps(1) - 2);
    assert!(state.turns.is_clear());
}

/// A copy that ran out of time because its owner's other projects used the turn isn't taken
/// for one that outlasts a turn: it takes no place, queues for none, and goes first in the next.
#[tokio::test]
async fn a_copy_cut_off_by_its_owners_others_goes_first_next_turn() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap(); // no longer due, yet it takes the turn's start
    sent_project_of(&mut c, "proj2", TENANT, &["a"]).await;
    (c.budget, c.round_wall) = (Duration::from_secs(5), Duration::ZERO);
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    c.r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let mut state = CopyState::default();
    let budget = c.budget;
    let late = async {
        arrived.notified().await;
        tokio::time::sleep(budget).await;
        release.notify_one();
    };
    // Bounded: if the copy never starts, the test must fail, not hang.
    let both = async { tokio::join!(c.copy_round(&mut state), late) };
    let (r, ()) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("the copy never sent anything");
    c.r.s3.state().hold_put = None;
    assert_eq!(r, CopyRoundReport::default(), "cut off, not queued");
    assert!(state.turns.is_clear());
    // One turn a round, and it starts with the copy cut off.
    assert_eq!(c.copy_round(&mut state).await.nightly, 1);
    assert_eq!(copies_of(&c, "proj2"), 1);
}

/// A project deleted while its copy waits half done, another while it queues: both are gone
/// from the bookkeeping and the work dir at the next round, and the place is free.
#[tokio::test]
async fn a_deleted_projects_place_is_freed() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    for id in ["a1", "a2"] {
        sent_project_of(&mut c, id, HOSTILE, &["a", "b"]).await;
    }
    one_step_a_round(&mut c);
    c.max_paused = 1;
    let mut state = CopyState::default();
    for _ in 0..4 {
        c.copy_round(&mut state).await;
    }
    assert!(state.turns.job("a1").is_some());
    assert!(
        state
            .turns
            .waits(&Owner::Tenant(HOSTILE.into()), "a2", c.max_paused)
    );
    for id in ["a1", "a2"] {
        c.r.control.tombstone_project(id).unwrap().unwrap();
    }
    c.copy_round(&mut state).await;
    assert!(state.turns.job("a1").is_none());
    for _ in 0..steps(1) {
        c.copy_round(&mut state).await;
    }
    assert_eq!(copies_of(&c, PROJECT), 1);
    assert!(state.turns.is_clear());
    c.assert_work_dir_empty();
}

/// A project deleted and registered by another tenant while its copy waits half done: the old
/// owner's copy is dropped, with its place, and nothing of it is recorded for the new one.
#[tokio::test]
async fn a_project_that_changed_owner_starts_again_as_the_new_ones() {
    let mut c = copy_rig(false).await;
    sent_project_of(&mut c, "moved", HOSTILE, &["a", "b"]).await;
    c.r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    one_step_a_round(&mut c);
    let mut state = CopyState::default();
    for _ in 0..3 {
        assert_eq!(c.copy_round(&mut state).await.paused, 1);
    }
    let old = state.turns.job("moved").unwrap().0.generation.clone();

    c.r.control.tombstone_project("moved").unwrap().unwrap();
    c.r.control.delete_project_data_key("moved").unwrap();
    assert!(c.r.control.clear_project_tombstone("moved").unwrap());
    std::fs::remove_dir_all(c.r.data_dir().join("objectstore").join("moved")).unwrap();
    drop(project_of(&c, "moved", "z-new").await);

    let r = c.copy_round(&mut state).await;
    assert_eq!((r.paused, r.keys_pending), (0, true), "a key of its own");
    assert_eq!(state.under_way(), 0, "the old owner's place is free");
    c.assert_work_dir_empty();
    let pending = c.r.control.pending_project_data_keys().unwrap();
    c.r.control.confirm_project_data_keys(&pending).unwrap();
    c.copy_round(&mut state).await;
    assert_ne!(state.turns.job("moved").unwrap().0.generation, old);
    for _ in 0..steps(0) {
        c.copy_round(&mut state).await;
    }
    assert_eq!(copies_of(&c, "moved"), 1, "the new one's only");
}

/// A project that lost more parts than a copy asks for is repaired a round at a time: each
/// copy queued some to be sent again, so each waits the first step only. One that got nowhere
/// waits longer every time.
#[tokio::test]
async fn progress_with_lost_parts_does_not_lengthen_the_wait() {
    let mut c = copy_rig(true).await;
    c.confirms = 1;
    c.put_sent(&["a", "b", "c", "d"]).await;
    c.r.s3
        .state()
        .objects
        .retain(|k, _| !k.starts_with(OBJECTS));
    let mut state = CopyState::default();
    let wait_over = |state: &mut CopyState| {
        let (n, until) = state.failures.get_mut(PROJECT).unwrap();
        let left = until.saturating_duration_since(Instant::now());
        *until = Instant::now();
        (*n, left)
    };
    for copy in 0..4 {
        let r = c.copy_round(&mut state).await;
        assert_eq!((r.failed, r.lost_parts), (1, 1), "copy {copy}");
        let (_, wait) = wait_over(&mut state);
        assert!(wait <= backoff(1), "copy {copy} waits {wait:?}");
        c.r.round().await; // sends what was queued
    }
    assert_eq!(c.copy_round(&mut state).await.nightly, 1);

    // Nothing requeued is no progress, whatever was found; nor is any other failure.
    let lost = |requeued| LostParts { found: 3, requeued }.into();
    assert_eq!(state.failed(PROJECT, &anyhow::anyhow!("no")), backoff(1));
    assert_eq!(state.failed(PROJECT, &anyhow::anyhow!("no")), backoff(2));
    assert_eq!(state.failed(PROJECT, &lost(0)), backoff(3));
    assert_eq!(state.failed(PROJECT, &lost(1)), backoff(1));
}
