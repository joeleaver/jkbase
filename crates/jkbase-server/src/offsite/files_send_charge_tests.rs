//! What each file counts against the read limit for its commits ([`FilesCtx::file_charge`]): how
//! fast files go by it, which pay, and that nobody waits for it but the next file.

use super::super::send_pass::pay;
use super::super::send_version::RETRY_SECS;
use super::tests::{PROJECT, Rig, rig};
use super::unreadable_tests::marked;
use super::*;
use jkbase_control::store::Usage;
use jkbase_objectstore::StorageClass;
use jkbase_pace::ReadLimit;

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

/// A file known to be unreadable, tried again in vain, pays nothing; once it reads again it pays as
/// any other.
#[tokio::test]
async fn a_file_tried_again_in_vain_pays_nothing() {
    const CHARGE: u64 = 1 << 30;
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
