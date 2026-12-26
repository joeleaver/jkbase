//! What a disk's uploads take from its owner's allowance.

use super::disk_copy::{DISK_COPIES_PER_DAY, Outcome, Shared, Skip, Turn};
use super::disk_stand_in::{Rig, limits, rig};
use anyhow::Result;
use jkbase_backup::ItemId;
use jkbase_control::store::Project;
use std::sync::Arc;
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
