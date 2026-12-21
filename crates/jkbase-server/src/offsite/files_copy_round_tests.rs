//! Index copies across rounds: the per-project time budget and the resume, the round's limit
//! and where the next starts, a delete's drain mid-copy, the per-item and per-tenant caps, and
//! the backoff after a failure. The rig is `files_copy_tests`'.

use super::tests::{CopyRig, backdated, copy_rig, ids};
use super::*;
use crate::offsite::files_send::tests::{PROJECT, TENANT};
use jkbase_backup::names::{OBJECTS, RECORDS};
use jkbase_control::store::{Project, ProjectState};
use std::sync::Arc;

const OTHER: &str = "proj2";

/// A second project of the same tenant, with an object store of its own and no data key.
async fn other_project(c: &CopyRig) {
    c.r.control
        .create_project(&Project {
            id: OTHER.into(),
            name: OTHER.into(),
            tenant_id: Some(TENANT.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let store = ObjectStore::open(c.r.data_dir().join("objectstore").join(OTHER)).unwrap();
    store.create_bucket("bkt").await.unwrap();
}

/// A copy with no time to spare stops after each page and carries on next turn from where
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
            }
            o => break o,
        }
        assert!(paused < 20, "never finishes");
    };
    assert_eq!(outcome, Outcome::Copied(CopySchedule::Nightly));
    assert!(paused >= 5, "a page a turn: {paused}");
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

/// A round past its limit stops after the turn it is on, and the next starts after it; a
/// copy under way goes first whatever the order.
#[tokio::test]
async fn a_round_stops_at_its_limit_and_the_next_resumes() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    other_project(&c).await;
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
    other_project(&c).await;
    (c.round_wall, c.budget, c.page) = (Duration::ZERO, Duration::ZERO, 1);
    let mut state = CopyState::default();
    assert_eq!(c.copy_round(&mut state).await.paused, 1);
    for _ in 0..2 {
        let r = c.copy_round(&mut state).await;
        assert_eq!(
            (r.paused, r.keys_pending),
            (1, false),
            "the copy under way first"
        );
    }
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
    other_project(&c).await;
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
