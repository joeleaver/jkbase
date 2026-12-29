//! What a disk's uploads take from its owner's allowance.

use super::disk_copy::NotFrozen;
use super::disk_copy::{DISK_COPIES_PER_DAY, Outcome, Shared, Skip, Turn};
use super::disk_limits::DiskLimits;
use super::disk_round::{DiskLane, DiskReport, DiskState, Size};
use super::disk_stand_in::{Rig, limits, rig};
use anyhow::{Result, anyhow};
use jkbase_backup::ItemId;
use jkbase_control::store::Project;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

async fn copy(r: &Rig, (p, item): &(Project, ItemId)) -> Result<Outcome> {
    let (devices, turn) = (r.devices(), Turn::default());
    let shared = Shared {
        limits: limits(),
        ..Shared::default()
    };
    r.worker.copy_disk(&devices, &shared, p, *item, &turn).await
}

/// Turning backups off and on makes a new item, but buys no uploads: each counts from its start,
/// also when nothing comes of it.
#[tokio::test]
async fn uploads_given_up_use_up_the_allowance() {
    let r = rig().await;
    let mut p = r.project("p", "t");
    // Its key first, or that control store is what is held.
    let generation = p.0.generation.clone().unwrap();
    r.worker.sealing_key("p", &generation).await.unwrap();
    for _ in 0..DISK_COPIES_PER_DAY {
        let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        r.s3.state().hold_put = Some((arrived.clone(), release));
        let off = async {
            arrived.notified().await;
            Rig::turn_off(&r.store, &p.0);
        };
        let (copied, ()) = tokio::join!(copy(&r, &p), off);
        assert_eq!(copied.unwrap(), Outcome::Skipped(Skip::Off));
        p.1 = r.turn_on(&p.0);
    }
    r.log();
    let copied = copy(&r, &p).await.unwrap();
    assert_eq!(copied, Outcome::Skipped(Skip::Allowance));
    assert!(r.log().is_empty(), "frozen for nothing");
    r.assert_no_copy(&p.1);
}

/// The allowance was there before the freeze, and used up by another of its owner's disks meanwhile:
/// nothing is sent.
#[tokio::test]
async fn an_allowance_used_up_meanwhile_stops_the_upload() {
    let r = rig().await;
    let p = r.project("p", "t");
    let (store, item) = (r.store.clone(), p.1);
    let hook = move |_: &str| {
        for file in ["a", "b"] {
            let begun = store.begin_backup_upload(&item, file, DISK_COPIES_PER_DAY);
            assert!(begun.unwrap());
        }
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(hook));
    let copied = copy(&r, &p).await.unwrap();
    assert_eq!(copied, Outcome::Skipped(Skip::Allowance));
    assert_eq!(r.held("o/"), 0);
    r.assert_no_copy(&p.1);
}

const HOUR: Duration = Duration::from_secs(60 * 60);

/// A server just started, with the wait after a failed upload that is production's.
fn started() -> DiskState {
    DiskState::with(DiskLimits {
        send_again: DiskLimits::default().send_again,
        ..limits()
    })
}

async fn round(r: &Rig, state: &DiskState) -> DiskReport {
    let (devices, mut lane) = (r.devices(), DiskLane::new(Size::Small));
    let report = r.worker.disks_round(&devices, state, &mut lane).await;
    r.assert_nothing_left();
    report.unwrap()
}

/// Whether a round tried nothing at all.
async fn is_left_alone(r: &Rig, state: &DiskState) -> bool {
    r.log();
    let report = round(r, state).await;
    report.done.is_empty() && report.failed.is_empty() && r.log().is_empty()
}

/// An outage of an hour or two takes one of the day's uploads, not both: also if the server is
/// restarted meanwhile.
#[tokio::test]
async fn after_a_failed_upload_a_disk_waits_for_hours() {
    let r = rig().await;
    let (_, item) = r.project("p", "t");
    let s3 = r.s3.state.clone();
    let outage = move |_: &str| s3.lock().unwrap().refuse_puts = true;
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(outage));
    let state = started();
    assert_eq!(round(&r, &state).await.failed, [("p".to_string(), 1)]);
    assert!(state.next_retry(Size::Small) > 3 * HOUR);
    *r.devices.on_freeze.lock().unwrap() = None;
    r.s3.state().refuse_puts = false;
    assert!(is_left_alone(&r, &state).await);
    assert!(is_left_alone(&r, &started()).await, "after a restart");
    // The wait over, the second upload is there to be used.
    let report = round(&r, &DiskState::with(limits())).await;
    assert_eq!(report.done, [("p".to_string(), Outcome::Copied)]);
    assert_eq!(r.copies(&item).len(), 1);
}

/// One the server's own end cut off has taken an upload too.
#[tokio::test]
async fn an_upload_cut_off_by_a_restart_is_waited_after() {
    let r = rig().await;
    let (p, _) = r.project("p", "t");
    let generation = p.generation.clone().unwrap();
    r.worker.sealing_key("p", &generation).await.unwrap();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release));
    let state = started();
    tokio::select! {
        _ = round(&r, &state) => panic!("it can't end"),
        () = arrived.notified() => {}
    }
    assert!(is_left_alone(&r, &started()).await);
}

/// What fails before anything is sent has taken none, and is tried again soon, or at once by a server
/// just started.
#[tokio::test]
async fn a_failure_before_the_upload_is_tried_again_soon() {
    let r = rig().await;
    r.project("p", "t");
    let why = NotFrozen::Failed(anyhow!("no"));
    r.devices.said().refuse.push_back(why);
    let state = started();
    assert_eq!(round(&r, &state).await.failed.len(), 1);
    assert!(state.next_retry(Size::Small) <= HOUR / 12);
    let report = round(&r, &started()).await;
    assert_eq!(report.done, [("p".to_string(), Outcome::Copied)]);
}
