//! What each file counts against the read limit for its commits ([`FilesCtx::file_charge`]): how
//! fast files go by it, which pay, and that nobody waits for it but the next file.

use super::super::files_ledger::tests::three_segments;
use super::super::send_pass::pay;
use super::super::send_version::RETRY_SECS;
use super::tests::{PROJECT, Rig, rig};
use super::unreadable_tests::marked;
use super::*;
use jkbase_control::store::Usage;
use jkbase_objectstore::StorageClass;
use jkbase_pace::ReadLimit;
use std::sync::Arc;
use tokio::sync::Notify;

const MB: u64 = 1_000_000;

/// `r`'s sender, reading under `limit`.
pub(in crate::offsite) fn limited(r: &mut Rig, limit: &ReadLimit) {
    let work = r._dir.path().join("work");
    let keys = vec![r.keys.recovery.clone()];
    let class = jkbase_s3::StorageClass::Standard;
    let sender = Sender::new(r.s3.client(), keys, class, work).unwrap();
    r.sender = sender.with_read_limit(limit.clone());
}

fn ctx(r: &Rig, file_charge: u64) -> FilesCtx<'_> {
    FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge,
    }
}

/// One pass at `file_charge`.
async fn pass(r: &mut Rig, key: &DataKey, file_charge: u64) -> SendReport {
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let mut state = std::mem::take(&mut r.state);
    let ctx = ctx(r, file_charge);
    let sent = send_project(ctx, &r.svc, &r.store, &inc, key, &gate, &mut state).await;
    r.state = state;
    sent.unwrap()
}

/// At the defaults files go at 1.25 a second however small, though a charge is many slices of the
/// limit; another lane reading meanwhile gets as much of it as they do.
#[tokio::test(start_paused = true)]
async fn files_go_no_faster_than_their_charge() {
    let mut r = rig().await;
    let limit = ReadLimit::bytes_per_sec(5 * MB);
    limited(&mut r, &limit);
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let ten = async {
        let start = Instant::now();
        for _ in 0..10 {
            assert!(pay(&limit, &gate, 4 * MB).await);
        }
        start.elapsed().as_secs_f64()
    };
    let took = ten.await;
    assert!((7.8..=8.2).contains(&took), "{took}");

    let start = Instant::now();
    let files = async {
        for _ in 0..10 {
            pay(&limit, &gate, 4 * MB).await;
        }
        start.elapsed().as_secs_f64()
    };
    let other = async {
        limit.take(20 * MB).await;
        start.elapsed().as_secs_f64()
    };
    let (files, other) = tokio::join!(files, other);
    assert!((7.6..=8.4).contains(&other), "half the rate: {other}");
    assert!((11.6..=12.4).contains(&files), "{files}");
}

/// Off, it costs no time and counts nothing.
#[tokio::test(start_paused = true)]
async fn no_charge_waits_for_nothing() {
    let mut r = rig().await;
    let limit = ReadLimit::bytes_per_sec(1);
    limited(&mut r, &limit);
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let start = Instant::now();
    assert!(pay(&limit, &gate, 0).await);
    assert!(start.elapsed().is_zero());
    assert_eq!(limit.taken(), 0);
}

/// Each version sent pays once, whatever its size and segments, those sent together once between
/// them, and so does one that failed to send or was found unreadable. One found gone pays nothing,
/// nor does a second pass over nothing.
#[tokio::test]
async fn every_version_tried_pays_once_but_one_that_is_gone() {
    const CHARGE: u64 = 1 << 40;
    let mut r = rig().await;
    let key = r.confirm_key();
    let limit = ReadLimit::bytes_per_sec(u64::MAX);
    limited(&mut r, &limit);
    let mut before = 0;
    // The bytes read are far fewer than one charge.
    let mut charges = || {
        let paid = limit.taken() / CHARGE;
        std::mem::replace(&mut before, paid).abs_diff(paid)
    };
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.put("empty", b"", StorageClass::Standard).await;
    three_segments(&r).await;
    let sent = pass(&mut r, &key, CHARGE).await;
    assert_eq!((sent.named, sent.files), (3, 5));
    assert_eq!(charges(), 2, "two together, one alone");
    pass(&mut r, &key, CHARGE).await;
    assert_eq!(charges(), 0, "nothing to send");

    r.put("b", b"beta", StorageClass::Standard).await;
    r.s3.state().refuse_puts = true;
    assert_eq!(pass(&mut r, &key, CHARGE).await.failed, 1);
    assert_eq!(charges(), 1);
    r.s3.state().refuse_puts = false;
    assert_eq!(pass(&mut r, &key, CHARGE).await.named, 1);
    assert_eq!(charges(), 1);

    r.put("lost", b"lost", StorageClass::Standard).await;
    let job = r.store.next_backup_batch(1).await.unwrap().remove(0);
    let eio = jkbase_objectstore::ReadFault::Open(libc::EIO);
    r.store.set_read_fault(&job.segments[0].id, Some(eio));
    assert_eq!(pass(&mut r, &key, CHARGE).await.unreadable, 1);
    assert_eq!(charges(), 1);
    r.store.delete_object("bkt", "lost").await.unwrap();
}

/// A file overwritten while the one before it is paid for is gone when its turn comes: it pays
/// nothing, and what replaced it goes in its place.
#[tokio::test]
async fn a_file_gone_by_its_turn_pays_nothing() {
    let mut r = rig().await;
    let key = r.confirm_key();
    // Two seconds a charge: long enough to overwrite "b" in.
    let limit = ReadLimit::bytes_per_sec(50 * MB);
    limited(&mut r, &limit);
    // Too large to go together.
    let body = vec![1; 4 * MB as usize];
    for k in ["a", "b"] {
        r.put(k, &body, StorageClass::Standard).await;
    }
    let (store, control) = (r.store.clone(), r.control.clone());
    let overwrite = async {
        while store.backup_named().await.unwrap().1 == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        store
            .put_object("bkt", "b", &b"second"[..], "text/plain", None)
            .await
            .unwrap();
        drop(control);
    };
    let (sent, ()) = tokio::join!(pass(&mut r, &key, 100 * MB), overwrite);
    assert_eq!((sent.named, sent.stale, sent.files), (2, 1, 2));
    assert_eq!(limit.taken() / (100 * MB), 2);
    r.assert_settled().await;
}

/// A delete waits for no file to be paid for. By then the file is settled: nothing is booked, and
/// what it holds off-host is counted.
#[tokio::test]
async fn a_delete_ends_the_wait_for_a_charge() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let limit = ReadLimit::bytes_per_sec(100 * MB);
    limited(&mut r, &limit);
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.put("b", b"beta", StorageClass::Standard).await;
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let mut state = FilesState::default();
    let hours = 1_000_000 * MB;
    let send = async {
        let sent = send_project(
            ctx(&r, hours),
            &r.svc,
            &r.store,
            &inc,
            &key,
            &gate,
            &mut state,
        );
        let sent = sent.await.unwrap();
        drop(gate);
        sent
    };
    let delete = async {
        // Paying has begun: more is counted than was read.
        while limit.taken() < MB {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(r.usage().reserved, Usage::default());
        r.gates.drain(PROJECT, Duration::from_secs(20)).await
    };
    let both = async { tokio::join!(send, delete) };
    let (sent, drained) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("the pass lets go");
    drained.unwrap();
    assert!(sent.interrupted);
    assert_eq!((sent.named, sent.files), (2, 2), "together");
    assert_eq!(r.usage().named.files, 2);
}

/// A file whose first part was sent before its delete took the rest away pays: its commits were
/// made.
#[tokio::test]
async fn a_file_replaced_after_an_upload_pays() {
    const CHARGE: u64 = 1 << 40;
    let mut r = rig().await;
    let key = r.confirm_key();
    let limit = ReadLimit::bytes_per_sec(u64::MAX);
    limited(&mut r, &limit);
    three_segments(&r).await;
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let (store, bucket) = (r.store.clone(), "bkt");
    let object = r.store.next_backup_batch(1).await.unwrap().remove(0).key;
    let delete = async {
        arrived.notified().await;
        store.delete_object(bucket, &object).await.unwrap();
        release.notify_one();
    };
    let (sent, ()) = tokio::join!(pass(&mut r, &key, CHARGE), delete);
    assert_eq!((sent.stale, sent.files, sent.named), (1, 1, 0));
    assert_eq!(limit.taken() / CHARGE, 1);
}

/// A file known to be unreadable, tried again in vain, pays nothing; once it reads again it pays as
/// any other.
#[tokio::test]
async fn a_file_tried_again_in_vain_pays_nothing() {
    const CHARGE: u64 = 1 << 40;
    let mut r = rig().await;
    let key = r.confirm_key();
    let limit = ReadLimit::bytes_per_sec(u64::MAX);
    limited(&mut r, &limit);
    r.put("a", b"alpha", StorageClass::Standard).await;
    let segment = r
        .store
        .next_backup_batch(1)
        .await
        .unwrap()
        .remove(0)
        .segments[0]
        .id
        .clone();
    let eio = jkbase_objectstore::ReadFault::Open(libc::EIO);
    r.store.set_read_fault(&segment, Some(eio));
    marked(&r, "a", RETRY_SECS).await;
    assert_eq!(pass(&mut r, &key, CHARGE).await.unreadable, 1);
    assert_eq!(limit.taken() / CHARGE, 0);
    r.store.set_read_fault(&segment, None);
    marked(&r, "a", RETRY_SECS).await;
    assert_eq!(pass(&mut r, &key, CHARGE).await.named, 1);
    assert_eq!(limit.taken() / CHARGE, 1);
}
