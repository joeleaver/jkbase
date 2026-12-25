//! Uploads whose fate a pass must learn from the provider, and tenants changing a version
//! while its files are in flight.

use super::super::files_send::tests::{PROJECT, Rig, rig};
use super::super::files_send::unreadable_tests::{Damage, damage};
use super::super::files_send::{FilesCtx, SendLimits, SendReport, send_project};
use super::{Doubts, LookUps, resolve};
use jkbase_backup::FileRole;
use jkbase_objectstore::{BackupJob, ReadFault, StorageClass};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::io::StreamReader;

async fn head_job(r: &Rig) -> BackupJob {
    r.store.next_backup_batch(1).await.unwrap().remove(0)
}

/// Upload `job`'s first segment under `id` as a send would, journal included, and stop
/// before recording it: a sender that died (or lost the reply) after the upload.
pub(super) async fn upload_unrecorded(r: &Rig, key: &DataKey, job: &BackupJob, id: ObjectId) {
    let seg = &job.segments[0];
    r.store
        .begin_segment_send(
            job,
            &seg.id,
            &id.to_hex(),
            jkbase_seal::sealed_len(seg.size).unwrap(),
        )
        .await
        .unwrap();
    let src = StreamReader::new(r.store.local_source(seg).await.unwrap());
    r.sender
        .send_stream(key, id, src, seg.size, Encoding::None, FileRole::Part)
        .await
        .unwrap();
}

/// A pass while `meddle` runs once the pass's first upload reaches the provider (held there
/// until `meddle` is done).
async fn pass_meddled<F: std::future::Future<Output = ()>>(
    r: &mut Rig,
    key: &DataKey,
    meddle: impl FnOnce(Arc<jkbase_objectstore::ObjectStore>) -> F,
) -> SendReport {
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let inc = r.inc();
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 0,
    };
    let store = r.store.clone();
    let meddler = async {
        arrived.notified().await;
        meddle(store).await;
        release.notify_one();
    };
    let (report, ()) = tokio::join!(
        send_project(ctx, &r.svc, &r.store, &inc, key, &gate, &mut r.state),
        meddler
    );
    report.unwrap()
}

/// A lost reply: the file arrived whole. The pass finds it by its id, checks its bytes and
/// records it, without sending it again, then names the version.
#[tokio::test]
async fn an_upload_that_arrived_is_finished_not_sent_again() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", &vec![3u8; 100_000], StorageClass::Standard)
        .await;
    let job = head_job(&r).await;
    let id = ObjectId::random();
    upload_unrecorded(&r, &key, &job, id).await;
    let before = r.versions();
    let report = r.pass(&key).await;
    assert_eq!(report.resolved.finished, 1);
    assert_eq!(report.named, 1);
    assert_eq!(report.files, 0, "nothing left to upload");
    assert_eq!(r.versions(), before, "no second upload");
    assert_eq!(r.parts().await, [(job.segments[0].id.clone(), id.to_hex())]);
    // The dead sender's booking went with it: the first pass's sweep counts the file in the
    // tail before anything is sent (P0-LED-2), so it is counted twice until its lock ends.
    assert_eq!(r.usage().tail.files, 1);
    r.assert_settled().await;
}

/// An upload that never arrived (the PUT was refused, or the sender died first) is abandoned
/// at the next pass, and the segment goes again under a fresh id: an id is never reused.
#[tokio::test]
async fn an_upload_that_never_arrived_goes_again_under_a_new_id() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.s3.state().refuse_puts = true;
    let failed = r.pass(&key).await;
    assert_eq!((failed.failed, failed.named), (1, 0));
    let pending = r.store.pending_sends(None, 100).await.unwrap();
    assert_eq!(pending.len(), 1, "fate unknown to the sender: left to ask");
    assert_eq!(r.usage().reserved.bytes, 0, "booking given back");
    r.s3.state().refuse_puts = false;

    let report = r.pass(&key).await;
    assert_eq!(report.resolved.abandoned, 1);
    assert_eq!(report.named, 1);
    let parts = r.parts().await;
    assert_ne!(parts[0].1, pending[0].file_id, "a fresh id");
    assert_eq!(r.names(), [format!("o/{}", parts[0].1)]);
    r.assert_settled().await;
}

/// Bytes at the provider under a pending id that aren't the segment's (other bytes, or a
/// version no longer live) are never named: they are counted to the tail at the provider's
/// size, and the live version goes again under a fresh id.
#[tokio::test]
async fn an_upload_not_provably_ours_is_counted_not_named() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"the real bytes", StorageClass::Standard).await;
    let job = head_job(&r).await;
    let seg = &job.segments[0];
    let forged = ObjectId::random();
    r.store
        .begin_segment_send(
            &job,
            &seg.id,
            &forged.to_hex(),
            jkbase_seal::sealed_len(seg.size).unwrap(),
        )
        .await
        .unwrap();
    let other = std::io::Cursor::new(b"other  bytes!!".to_vec());
    r.sender
        .send_stream(
            &key,
            forged,
            other,
            seg.size,
            Encoding::None,
            FileRole::Part,
        )
        .await
        .unwrap();
    // And a second key whose version was overwritten after its upload landed.
    r.put("b", b"old", StorageClass::Standard).await;
    let b_job = r
        .store
        .next_backup_batch(2)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.key == "b")
        .unwrap();
    let gone = ObjectId::random();
    upload_unrecorded(&r, &key, &b_job, gone).await;
    r.put("b", b"newer", StorageClass::Standard).await;
    let sizes = |id: &ObjectId| {
        r.s3.state().objects[&format!("o/{}", id.to_hex())][0]
            .data
            .as_ref()
            .unwrap()
            .len() as u64
    };
    let counted = sizes(&forged) + sizes(&gone);

    let report = r.pass(&key).await;
    assert_eq!(report.resolved.counted, 2);
    assert_eq!(report.named, 2, "a, and b's newer version");
    let u = r.usage();
    assert_eq!((u.tail.files, u.tail.bytes), (2, counted));
    let ids: Vec<_> = r.parts().await.into_iter().map(|(_, f)| f).collect();
    assert!(!ids.contains(&forged.to_hex()) && !ids.contains(&gone.to_hex()));
    assert_eq!(r.names().len(), 4, "two counted, two named");
    r.assert_settled().await;
}

/// A tenant's overwrite while a version's file is in flight: the version is still named (it
/// is the newest off-host), then the newer one goes in the same pass, and the older file
/// leaves the named total for the tail, counted once.
#[tokio::test]
async fn an_overwrite_during_a_send_names_the_older_then_the_newer() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"first", StorageClass::Standard).await;
    let first = head_job(&r).await;
    let report = pass_meddled(&mut r, &key, |s| async move {
        s.put_object("bkt", "a", &b"second!"[..], "text/plain", None)
            .await
            .unwrap();
    })
    .await;
    assert_eq!((report.named, report.stale, report.files), (2, 0, 2));
    let named = r.parts().await;
    assert_eq!(named.len(), 1);
    assert_ne!(
        named[0].0, first.segments[0].id,
        "the newer version replaced it"
    );
    let u = r.usage();
    assert_eq!(u.tail.files, 1, "the older file, counted once");
    assert_eq!(r.store.backup_named().await.unwrap().1, 1);
    r.assert_settled().await;
    r.pass(&key).await;
    assert_eq!(r.usage().tail.files, 1, "no double count on a repeat");
}

/// A delete and recreate while the old version's file is in flight: the old version is
/// stale (another incarnation of the key), its file goes outbox to tail, and the new one is
/// named in the same pass.
#[tokio::test]
async fn a_delete_during_a_send_sends_its_file_to_the_tail() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"doomed", StorageClass::Standard).await;
    let report = pass_meddled(&mut r, &key, |s| async move {
        s.delete_object("bkt", "a").await.unwrap();
        s.put_object("bkt", "a", &b"reborn"[..], "text/plain", None)
            .await
            .unwrap();
    })
    .await;
    assert_eq!((report.named, report.stale), (1, 1));
    let u = r.usage();
    assert_eq!(u.tail.files, 1, "the stale file is counted");
    assert!(
        r.store.drain_unnamed(10).await.unwrap().is_empty(),
        "outbox handed over"
    );
    assert_eq!(r.names().len(), 2);
    r.assert_settled().await;
}

/// An upload that arrived, of a segment that can no longer be read here, can't be checked: it is
/// counted and given up, and the project's other files are sent.
#[tokio::test]
async fn an_upload_of_an_unreadable_segment_blocks_no_other_file() {
    for how in [Damage::Lost, Damage::Cut, Damage::Unread] {
        let mut r = rig().await;
        let key = r.confirm_key();
        r.put("a", b"alpha", StorageClass::Standard).await;
        let job = head_job(&r).await;
        upload_unrecorded(&r, &key, &job, ObjectId::random()).await;
        r.put("good", b"alpha", StorageClass::Standard).await;
        damage(&r, "a", how).await;
        let report = r.pass(&key).await;
        assert_eq!(report.resolved.counted, 1, "{how:?}");
        assert_eq!((report.named, report.unreadable), (1, 1), "{how:?}");
        assert_eq!(r.usage().tail.files, 1);
        r.assert_settled().await;
    }
}

/// While the server is short of handles or memory nothing can be checked, so nothing is given up:
/// the pass ends, and once it can read again the upload is found whole and named.
#[tokio::test]
async fn an_upload_is_not_given_up_for_want_of_handles() {
    for how in [ReadFault::Open(libc::EMFILE), ReadFault::Read(libc::ENOMEM)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        r.put("a", b"alpha", StorageClass::Standard).await;
        let job = head_job(&r).await;
        upload_unrecorded(&r, &key, &job, ObjectId::random()).await;
        let segment = &job.segments[0].id;
        r.store.set_read_fault(segment, Some(how.clone()));
        let resolved = resolve(
            (&r.control, &r.sender, LookUps::default()),
            &r.store,
            &r.inc(),
            &key,
            &mut Doubts::default(),
        )
        .await;
        assert!(resolved.is_err(), "{how:?}");
        assert_eq!(r.store.pending_sends(None, 9).await.unwrap().len(), 1);
        assert_eq!(r.usage().tail.files, 0);
        r.store.set_read_fault(segment, None);
        let report = r.pass(&key).await;
        assert_eq!((report.resolved.finished, report.named), (1, 1));
        assert_eq!(r.versions(), 1, "no second upload");
    }
}
