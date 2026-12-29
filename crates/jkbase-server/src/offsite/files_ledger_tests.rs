//! Letting go of a version (P0-LED-2): a delete's drain, a failed send and a crash before the
//! named total each leave every off-host file counted, over the fake S3 and made-up data.

use super::files_send::tests::{PROJECT, Rig, TENANT, rig};
use super::files_send::{FilesCtx, FilesState, SendLimits, send_project};
use super::now_unix;
use jkbase_control::store::{LedgerOwner, Usage};
use jkbase_seal::sealed_len;
use jkbase_storage::files_ledger::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::Notify;

const PART: usize = 5 * 1024 * 1024;

/// Key `big` as three segments: two full parts and a short tail.
pub(in crate::offsite) async fn three_segments(r: &Rig) -> Usage {
    let s = &r.store;
    let up = s
        .create_multipart("bkt", "big", "application/octet-stream", None)
        .await
        .unwrap();
    let parts: [&[u8]; 3] = [&vec![1u8; PART], &vec![2u8; PART], b"tail"];
    for (n, body) in parts.iter().enumerate() {
        s.upload_part("bkt", &up, n as u32 + 1, *body, None)
            .await
            .unwrap();
    }
    s.complete_multipart("bkt", "big", &up, &[1, 2, 3])
        .await
        .unwrap();
    let bytes = parts
        .iter()
        .map(|p| sealed_len(p.len() as u64).unwrap())
        .sum();
    Usage { bytes, files: 3 }
}

fn ctx(r: &Rig) -> FilesCtx<'_> {
    FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 0,
    }
}

/// A delete drains the pass while the third segment is uploading: the two sent and the one in
/// flight are all in the owner's tail before the booking goes, and the root's release then
/// counts nothing twice.
#[tokio::test]
async fn a_delete_mid_version_counts_the_sent_and_the_in_flight() {
    let r = rig().await;
    let key = r.confirm_key();
    let all = three_segments(&r).await;
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = r.s3.state();
        s.hold_put = Some((arrived.clone(), release.clone()));
        s.puts_allowed = 2;
    }
    let inc = r.inc();
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let (control, gates) = (r.control.clone(), r.gates.clone());
    let send = async {
        let report = send_project(
            ctx(&r),
            &r.svc,
            &r.store,
            &inc,
            &key,
            &gate,
            &mut FilesState::default(),
        )
        .await
        .unwrap();
        drop(gate);
        report
    };
    let delete = async {
        arrived.notified().await;
        control.tombstone_project(PROJECT).unwrap().unwrap();
        gates.drain(PROJECT, Duration::from_secs(30)).await.unwrap()
    };
    let (report, drained) = tokio::join!(send, delete);
    release.notify_one();
    assert!(report.interrupted);
    assert_eq!(report.named, 0);
    let u = r.usage();
    assert_eq!(u.tail, all, "two sent, one in flight");
    assert_eq!((u.named, u.reserved), (Usage::default(), Usage::default()));
    assert_eq!(r.store.pending_sends(None, 10).await.unwrap().len(), 1);
    count_deleted(&r.control, &r.store, PROJECT, now_unix())
        .await
        .unwrap();
    assert_eq!(r.usage().tail, all, "the release dedupes by file id");
    drop(drained);
}

/// A crash after the engine named a version, before the ledger's named total grew: the
/// delete's release, and a late hand-over of the cut pass, top the tail up by the version.
/// Repeats add nothing.
#[tokio::test]
async fn a_cut_between_naming_and_the_named_total_still_counts() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", jkbase_objectstore::StorageClass::Standard)
        .await;
    assert_eq!(r.pass(&key).await.named, 1);
    let (bytes, files) = r.store.backup_named().await.unwrap();
    let inc = r.inc();
    assert_eq!(
        r.control
            .set_backup_named(PROJECT, &inc.generation, 0, 0)
            .unwrap(),
        Some(true),
        "the total from before the version"
    );
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    assert_eq!(r.usage().tail, Usage::default());
    count_deleted(&r.control, &r.store, PROJECT, now_unix())
        .await
        .unwrap();
    assert_eq!(r.usage().tail, Usage { bytes, files });
    hand_over(&r.control, &r.store, &inc).await.unwrap();
    count_deleted(&r.control, &r.store, PROJECT, now_unix())
        .await
        .unwrap();
    assert_eq!(r.usage().tail, Usage { bytes, files }, "counted once");
}

/// A live version whose third upload fails: the two files sent and the failed one (which may
/// have landed) are in the tail before its booking goes. The retry sends only the third
/// segment and names it; the tail keeps them until their lock ends (twice, never not at all).
#[tokio::test]
async fn a_failed_send_of_a_live_version_counts_its_uploads() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let all = three_segments(&r).await;
    {
        let mut s = r.s3.state();
        s.puts_allowed = 2;
        s.refuse_puts_after = true;
    }
    let first = r.pass(&key).await;
    assert_eq!((first.failed, first.named), (1, 0));
    let u = r.usage();
    assert_eq!(u.tail, all);
    assert_eq!((u.named, u.reserved), (Usage::default(), Usage::default()));

    let never = r.store.pending_sends(None, 9).await.unwrap()[0].sealed_size;
    r.s3.state().refuse_puts_after = false;
    let retry = r.pass(&key).await;
    assert_eq!(
        (retry.resolved.abandoned, retry.named, retry.files),
        (1, 1, 1)
    );
    // But for the one that never arrived.
    let u = r.usage();
    assert_eq!((u.tail.files, u.tail.bytes), (2, all.bytes - never));
    r.assert_settled().await;
}

/// Journal an upload of `key`'s first segment that never completes: a send cut mid-upload.
/// Returns its journalled start and sealed size.
async fn in_flight(r: &Rig, key: &str) -> (u64, u64) {
    r.put(
        key,
        b"in flight",
        jkbase_objectstore::StorageClass::Standard,
    )
    .await;
    let job = r
        .store
        .next_backup_batch(10)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.key == key)
        .unwrap();
    let size = sealed_len(9).unwrap();
    let id = jkbase_seal::ObjectId::random().to_hex();
    r.store
        .begin_segment_send(&job, &job.segments[0].id, &id, size)
        .await
        .unwrap();
    let pending = r.store.pending_sends(None, 10).await.unwrap();
    (pending[0].since, size)
}

/// The root's removal is what counts a send cut by the delete: an upload in flight and a
/// version named after the ledger's total. Removing the root without counting them first lets
/// their locked bytes leave the tenant's limit.
#[tokio::test]
async fn removing_a_deleted_root_counts_what_its_cut_send_left() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", jkbase_objectstore::StorageClass::Standard)
        .await;
    assert_eq!(r.pass(&key).await.named, 1);
    let (bytes, files) = r.store.backup_named().await.unwrap();
    let inc = r.inc();
    r.control
        .set_backup_named(PROJECT, &inc.generation, 0, 0)
        .unwrap();
    let (_, size) = in_flight(&r, "b").await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    assert_eq!(r.usage().tail, Usage::default());
    let data = r.data_dir();
    let control = r.control.clone();
    // The root is opened afresh by the hand-over: the rig's copy closes first.
    drop(r.svc);
    drop(Arc::try_unwrap(r.store).ok().unwrap());
    crate::objectstore_service::slow::handover::hand_over_root(
        &control,
        &data,
        PROJECT,
        Some(TENANT),
    )
    .await
    .unwrap();
    assert!(!data.join("objectstore").join(PROJECT).exists());
    let tail = control
        .backup_usage(LedgerOwner::Tenant(TENANT), now_unix())
        .unwrap()
        .tail;
    assert_eq!(
        tail,
        Usage {
            bytes: bytes + size,
            files: files + 1
        },
        "the named version and the upload in flight"
    );
}

/// An upload begun just before a UTC day boundary and counted after it: its lock starts no
/// earlier than the count, so the tail still holds it a second before count + 30 days (from
/// its start, expiry rounds up to the boundary + 30 days, earlier than that).
#[tokio::test]
async fn an_upload_in_flight_counts_from_when_it_is_counted() {
    const DAY: u64 = 86_400;
    let r = rig().await;
    r.confirm_key();
    let (since, size) = in_flight(&r, "b").await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    let counted_at = since.div_ceil(DAY) * DAY + 10;
    count_deleted(&r.control, &r.store, PROJECT, counted_at)
        .await
        .unwrap();
    let at = |t| {
        r.control
            .backup_usage(LedgerOwner::Tenant(TENANT), t)
            .unwrap()
            .tail
    };
    let lock_end = counted_at + 30 * DAY;
    assert_eq!(
        at(lock_end - 1),
        Usage {
            bytes: size,
            files: 1
        }
    );
}

/// Fail the commit after the next `ok` that `set`s its hook, and no other.
fn fail_one(set: impl Fn(Box<dyn Fn() -> bool + Send>), ok: usize) {
    let made = AtomicUsize::new(0);
    set(Box::new(move || made.fetch_add(1, SeqCst) != ok));
}

/// What a send booked stays booked if it can't be counted instead, though every later commit goes
/// well: what it uploaded is locked off-host, and nothing else counts it yet (P0-LED-1).
#[tokio::test]
async fn a_send_that_cannot_be_counted_keeps_its_booking() {
    // The first total, the booking, then settling. Of the index: journalled, named, then the
    // replaced file forgotten.
    for (ledger, commit) in [(true, 2), (false, 2)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        r.put("a", b"alpha", jkbase_objectstore::StorageClass::Standard)
            .await;
        r.pass(&key).await;
        r.put("a", b"beta", jkbase_objectstore::StorageClass::Standard)
            .await;
        let before = r.usage();
        if ledger {
            // One more: the replaced file's way to the tail.
            fail_one(|h| r.control.set_commit_hook(h), commit + 1);
        } else {
            fail_one(|h| r.store.set_commit_hook(h), commit);
        }
        let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
        let mut state = std::mem::take(&mut r.state);
        let sent = send_project(ctx(&r), &r.svc, &r.store, &inc, &key, &gate, &mut state).await;
        assert!(sent.is_err(), "ledger: {ledger}");
        let u = r.usage();
        assert_eq!(u.named, before.named, "ledger: {ledger}");
        let sealed = sealed_len(4).unwrap();
        let booked = Usage {
            bytes: sealed,
            files: 1,
        };
        assert_eq!(u.reserved, booked, "ledger: {ledger}");
    }
}

/// So does one let go of whose uploads can't be counted.
#[tokio::test]
async fn a_send_let_go_of_uncounted_keeps_its_booking() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.pass(&key).await;
    r.put("a", b"alpha", jkbase_objectstore::StorageClass::Standard)
        .await;
    r.s3.state().refuse_puts = true;
    // The first total and the booking go well, the tail's row doesn't.
    fail_one(|h| r.control.set_commit_hook(h), 2);
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let mut state = std::mem::take(&mut r.state);
    let sent = send_project(ctx(&r), &r.svc, &r.store, &inc, &key, &gate, &mut state).await;
    assert!(sent.is_err());
    let u = r.usage();
    assert_eq!((u.reserved.files, u.tail.files), (1, 0));
}

/// One that failed is remembered, so that what was sent of it is released once its file is deleted,
/// not only by the next start's sweep.
#[tokio::test]
async fn a_failed_send_is_released_once_deleted() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.pass(&key).await;
    three_segments(&r).await;
    {
        let mut s = r.s3.state();
        (s.puts_allowed, s.refuse_puts_after) = (1, true);
    }
    let sent = r.pass(&key).await;
    assert_eq!((sent.files, sent.failed), (1, 1));
    let object = r.store.next_backup_batch(1).await.unwrap().remove(0).key;
    r.store.delete_object("bkt", &object).await.unwrap();
    r.pass(&key).await;
    assert_eq!(r.usage().tail.files, 1, "the one that arrived");
    // A sweep finds nothing it would have to hand out.
    r.store.settle_uploads(None, 99).await.unwrap();
    assert!(r.store.drain_unnamed(99).await.unwrap().is_empty());
}

/// With more replaced files waiting than one hand-over takes, a version just sent is counted all the
/// same: the old total takes its booking over, until one that is up to date can be set.
#[tokio::test]
async fn a_send_behind_a_long_outbox_is_counted() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let many = (DRAIN * MAX_DRAINS) as u64;
    for n in 0..many {
        r.put(
            &format!("k{n}"),
            b"alpha",
            jkbase_objectstore::StorageClass::Standard,
        )
        .await;
    }
    r.pass(&key).await;
    let (inc, one) = (r.inc(), sealed_len(5).unwrap());
    for n in 0..many {
        let k = format!("k{n}");
        r.store.delete_object("bkt", &k).await.unwrap();
    }
    let files = |n| Usage {
        bytes: n * one,
        files: n,
    };
    let held = Held::take(&r.control, inc.owner(), one, 1).unwrap();
    hand_over_sent(&r.control, &r.store, &inc, held)
        .await
        .unwrap();
    let u = r.usage();
    assert_eq!((u.named, u.reserved), (files(many + 1), files(0)));
    assert_eq!(u.tail, files(many));
    hand_over(&r.control, &r.store, &inc).await.unwrap();
    let u = r.usage();
    assert_eq!((u.named, u.tail), (files(0), files(many)));
}
