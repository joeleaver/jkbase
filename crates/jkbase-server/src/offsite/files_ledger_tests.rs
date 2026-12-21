//! Letting go of a version (P0-LED-2): a delete's drain, a failed send and a crash before the
//! named total each leave every off-host file counted, over the fake S3 and made-up data.

use super::super::files_send::tests::{PROJECT, Rig, rig};
use super::super::files_send::{FilesCtx, FilesState, SendLimits, send_project};
use super::*;
use jkbase_control::store::Usage;
use jkbase_seal::sealed_len;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const PART: usize = 5 * 1024 * 1024;

/// Key `big` as three segments: two full parts and a short tail.
async fn three_segments(r: &Rig) -> Usage {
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
    count_deleted(&r.control, &r.store, PROJECT).await.unwrap();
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
    count_deleted(&r.control, &r.store, PROJECT).await.unwrap();
    assert_eq!(r.usage().tail, Usage { bytes, files });
    hand_over(&r.control, &r.store, &inc).await.unwrap();
    count_deleted(&r.control, &r.store, PROJECT).await.unwrap();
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

    r.s3.state().refuse_puts_after = false;
    let retry = r.pass(&key).await;
    assert_eq!(
        (retry.resolved.abandoned, retry.named, retry.files),
        (1, 1, 1)
    );
    assert_eq!(r.usage().tail, all);
    r.assert_settled().await;
}
