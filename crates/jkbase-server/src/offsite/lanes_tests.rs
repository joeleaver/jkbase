//! The lanes side by side, against two in-process buckets: what must go on while a large database
//! is read, that stopping waits for nothing, and that the control store's copies are counted.

use crate::offsite::config::Setup;
use crate::offsite::files_copy::tests::{CopyRig, backdated, copy_rig};
use crate::offsite::files_send::tests::PROJECT;
use crate::offsite::worker::{DbCopy, Worker, now_unix};
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::{ItemKind, Sender};
use jkbase_common::backup::WaitingWhy;
use jkbase_control::api::ObjectStoreHooks;
use jkbase_control::store::CopySchedule;
use jkbase_objectstore::StorageClass;
use jkbase_pace::ReadLimit;
use jkbase_s3::StorageClass as S3Class;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// A worker for `c`'s project and both its buckets, reading under `limit`.
fn worker(c: &mut CopyRig, limit: &ReadLimit) -> Worker {
    c.r.s3.state().lock_days = 30;
    c.hourly_s3.state().lock_days = 2;
    let hourly = c.hourly.take().unwrap();
    let nightly = Sender::new(
        c.r.s3.client(),
        vec![c.r.keys.recovery.clone()],
        S3Class::Standard,
        c.work.clone(),
    );
    let setup = Setup {
        sender: nightly.unwrap().with_read_limit(limit.clone()),
        file_charge: 0,
        offer_disk_backups: false,
        hourly: Some(hourly.with_read_limit(limit.clone())),
        keys: c.r.keys.clone(),
        work_dir: c.work.clone(),
        reports: Default::default(),
    };
    let files = Arc::new(OnceLock::new());
    assert!(files.set(c.r.svc.clone()).is_ok());
    Worker::new(setup, c.r.control.clone(), files)
}

fn names(s3: &FakeS3, prefix: &str) -> usize {
    CopyRig::bucket_names(s3, prefix).len()
}

/// A database that takes most of an hour to read stops neither the other lanes nor, once they are
/// dropped, anything: files are sent, the hourly index copy and both control stores go.
#[tokio::test]
async fn a_large_database_holds_up_nothing_else() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    backdated(&c, &c.item(), "r/n", 2 * 3600, CopySchedule::Nightly);
    c.r.put("b", b"not sent yet", StorageClass::Standard).await;
    let files = names(&c.r.s3, "o/");

    let limit = ReadLimit::bytes_per_sec(40_000_000);
    let mut w = worker(&mut c, &limit);
    w.tick = Duration::from_millis(100);
    let tar = tempfile::NamedTempFile::new().unwrap();
    tar.as_file().set_len(100 << 30).unwrap(); // sparse
    c.r.control.set_deployed_tier(PROJECT, "colocated").unwrap();
    let db = c.r.control.db_incarnation(PROJECT).unwrap().unwrap();
    w.queue().offer(DbCopy {
        project_id: PROJECT.into(),
        backup_id: "b".into(),
        generation: db.project_generation,
        db_incarnation: db.incarnation,
        tar: tar.path().into(),
        tar_sha256: "00".repeat(32),
        taken_unix: now_unix(),
    });
    let others_done = async {
        let done = || {
            names(&c.r.s3, "o/") > files
                && names(&c.r.s3, "control-store") == 1
                && names(&c.hourly_s3, "r/") == 1
                && names(&c.hourly_s3, "control-store") == 1
        };
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let time = Duration::from_secs(60);
    tokio::select! {
        () = w.run() => unreachable!(),
        r = tokio::time::timeout(time, others_done) => r.expect("held up"),
    }
    let items = c.r.control.list_backup_items(PROJECT).unwrap();
    let db = items.iter().find(|(_, i)| i.kind == ItemKind::Database);
    let copies = c.r.control.list_backup_copies(&db.unwrap().0).unwrap();
    assert!(copies.is_empty(), "still being read");

    // Dropped mid-read: the thread reading for it stops, and its temp file goes.
    let left = || std::fs::read_dir(&c.work).unwrap().count();
    let gone = async {
        while left() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let soon = Duration::from_secs(10);
    tokio::time::timeout(soon, gone)
        .await
        .expect("still reading");
}

/// The config's charge reaches the round: once, as the files go together.
#[tokio::test]
async fn a_round_of_files_counts_the_configs_charge() {
    const CHARGE: u64 = 1 << 40;
    let mut c = copy_rig(true).await;
    c.r.confirm_key();
    for k in ["a", "b"] {
        c.r.put(k, b"new", StorageClass::Standard).await;
    }
    let limit = ReadLimit::bytes_per_sec(u64::MAX);
    let mut w = worker(&mut c, &limit);
    w.setup.file_charge = CHARGE;
    w.send_files().await;
    assert_eq!(limit.taken() / CHARGE, 1);
}

/// A new project's first index copy waits until its files could be sent. The round that only finds
/// its data key pending sends none, so it doesn't count, though the key is confirmed right after.
#[tokio::test]
async fn a_first_copy_waits_out_a_round_that_found_the_key_pending() {
    let mut c = copy_rig(true).await;
    c.r.put("a", b"new", StorageClass::Standard).await;
    let w = worker(&mut c, &ReadLimit::none());
    c.item();
    // Times are in whole seconds: the rounds below begin after the item was made.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    w.send_files().await;
    w.copies_and_control().await;
    assert_eq!(names(&c.r.s3, "control-store"), 1, "confirms the key");
    w.copies_and_control().await;
    assert!(c.copies().is_empty(), "it would name no file");
    w.send_files().await;
    w.copies_and_control().await;
    assert_eq!(c.copies().len(), 1);
    assert_eq!(c.live_part_ids().await.len(), 1);
}

/// One project's pending key holds back no other's first copy.
#[tokio::test]
async fn a_first_copy_waits_for_no_other_projects_key() {
    let mut c = copy_rig(true).await;
    c.r.confirm_key();
    c.r.put("a", b"new", StorageClass::Standard).await;
    drop(c.r.project("other", "another tenant").await);
    let w = worker(&mut c, &ReadLimit::none());
    c.item();
    // As above: whole seconds.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    w.send_files().await;
    let pending = c.r.control.pending_project_data_keys().unwrap();
    assert_eq!(pending.len(), 1, "the other's");
    w.copies_and_control().await;
    assert_eq!(c.copies().len(), 1);
}

/// Whichever lane checks the locks, owners are shown what it found.
#[tokio::test]
async fn a_lock_check_shows_owners_whether_anything_is_sent() {
    let mut c = copy_rig(true).await;
    c.r.svc.backups_on();
    c.r.put("a", b"new", StorageClass::Standard).await;
    let w = worker(&mut c, &ReadLimit::none());
    let why = async || {
        let told = c.r.svc.backup_files(PROJECT).await.unwrap();
        told.unwrap().files.why
    };
    c.r.s3.state().lock_days = 1;
    assert!(!w.check_locks().await);
    assert_eq!(why().await, Some(WaitingWhy::SendingFailing));
    c.r.s3.state().lock_days = 30;
    assert!(w.check_locks().await);
    assert_eq!(why().await, Some(WaitingWhy::Queued));
}

/// The control store's copies: the snapshot, the hourly one's hash, then what is sealed and each
/// sealed file twice.
#[tokio::test]
async fn control_store_copies_are_counted() {
    let mut c = copy_rig(true).await;
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    let w = worker(&mut c, &limit);
    assert!(w.check_locks().await);
    let snapshot_len = || {
        let path: PathBuf = c.work.join("control-store-test.redb");
        c.r.control.snapshot_to(&path).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        std::fs::remove_file(&path).unwrap();
        len
    };
    let sealed = |s3: &FakeS3| {
        let mut s = s3.state();
        s.only_version("control-store").data.as_ref().unwrap().len() as u64
    };
    let len = snapshot_len();
    w.send_control_store().await.unwrap();
    let nightly = limit.taken();
    assert_eq!(nightly, 2 * len + 2 * sealed(&c.r.s3));
    let len = snapshot_len();
    w.send_hourly_control_store().await.unwrap();
    let hourly = limit.taken() - nightly;
    assert_eq!(hourly, 3 * len + 2 * sealed(&c.hourly_s3));
}
