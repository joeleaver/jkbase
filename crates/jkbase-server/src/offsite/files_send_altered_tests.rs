//! Files whose bytes changed on this server's disk since they were stored, at the size they had:
//! none becomes a backup, whichever way it is sent. The rig is `files_send_tests`'.

use super::tests::{PROJECT, Rig, rig};
use super::unreadable_tests::{job, left, marked, segment_file};
use super::*;
use crate::offsite::files_ledger::tests::three_segments;
use crate::offsite::send_version::{RETRY_SECS, Sent, send_version};
use crate::offsite::waiting_files::WaitingReports;
use jkbase_backup::FileRole;
use jkbase_control::api::ObjectStoreHooks;
use jkbase_objectstore::StorageClass::{Standard, StandardIa};
use jkbase_seal::{Encoding, ObjectId};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::io::StreamReader;

/// Flip one bit of segment `n` of the rig's project's queued file `key`, or flip it back.
async fn flip(r: &Rig, key: &str, n: usize) {
    let job = job(&r.store, key).await;
    flip_segment(r, &job.segments[n].id);
}

fn flip_segment(r: &Rig, segment: &str) {
    let path = segment_file(r, PROJECT, segment);
    let mut bytes = std::fs::read(&path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(&path, bytes).unwrap();
}

fn counts(p: &SendReport) -> (u64, u64, u64, u64) {
    (p.named, p.altered, p.unreadable, p.failed)
}

/// An altered file of one segment is never uploaded, however often it is tried; the version sent
/// before it stays the backup, others go, and once its bytes read right again it does too.
#[tokio::test]
async fn an_altered_file_is_not_sent_and_the_older_copy_stays() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"first", Standard).await;
    assert_eq!(counts(&r.pass(&key).await), (1, 0, 0, 0));
    let first = r.parts().await;

    r.put("a", b"second", Standard).await;
    r.put("b", b"beta", Standard).await;
    r.put("empty", b"", Standard).await;
    flip(&r, "a", 0).await;
    assert_eq!(counts(&r.pass(&key).await), (2, 1, 1, 0));
    assert_eq!(r.pass(&key).await.tried, 0, "not due yet");
    for _ in 0..2 {
        assert_eq!(r.versions(), 3);
        assert_eq!(left(&r).await, ["a"]);
        assert!(r.parts().await.contains(&first[0]));
        r.assert_settled().await;
        marked(&r, "a", RETRY_SECS).await;
        assert_eq!(counts(&r.pass(&key).await), (0, 1, 1, 0));
    }
    flip(&r, "a", 0).await;
    marked(&r, "a", RETRY_SECS).await;
    assert_eq!(counts(&r.pass(&key).await), (1, 0, 0, 0));
    assert!(!r.parts().await.contains(&first[0]));
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 0);
    r.assert_settled().await;
}

/// Whichever part of several is altered, the version isn't named, and its uploads are made once.
/// When it reads right again only what was sent wrong goes again, and no copy names the wrong file.
#[tokio::test]
async fn an_altered_part_keeps_its_file_from_being_named() {
    for n in 0..3 {
        let mut r = rig().await;
        let key = r.confirm_key();
        three_segments(&r).await;
        let segment = job(&r.store, "big").await.segments[n].id.clone();
        flip(&r, "big", n).await;
        for _ in 0..3 {
            assert_eq!(counts(&r.pass(&key).await), (0, 1, 1, 0), "part {n}");
            assert_eq!((r.versions(), r.usage().tail.files), (2, 2));
            assert!(r.parts().await.is_empty());
            r.assert_settled().await;
            marked(&r, "big", RETRY_SECS).await;
        }
        let before = r.names();
        flip(&r, "big", n).await;
        assert_eq!(counts(&r.pass(&key).await), (1, 0, 0, 0), "part {n}");
        let again = usize::from(n < 2); // the last was never uploaded
        assert_eq!(r.versions(), 3 + again);
        assert_eq!(
            r.usage().tail.files,
            2,
            "each counted once, until its lock ends"
        );
        let parts = r.parts().await;
        assert_eq!(parts.len(), 3);
        let (_, file) = parts.iter().find(|(s, _)| *s == segment).unwrap();
        assert!(!before.contains(&format!("o/{file}")));
        r.assert_settled().await;
    }
}

/// A send cut off and taken up by another process is judged by what the first one read: wrong then,
/// it isn't named though the disk reads right by now; right then, what the disk did since is no
/// matter.
#[tokio::test]
async fn a_resumed_send_is_judged_by_what_was_sent() {
    for wrong in [true, false] {
        let mut r = rig().await;
        let key = r.confirm_key();
        three_segments(&r).await;
        if wrong {
            flip(&r, "big", 0).await;
        }
        {
            let mut s = r.s3.state();
            (s.puts_allowed, s.refuse_puts_after) = (1, true);
        }
        assert_eq!(r.pass(&key).await.failed, 1);
        assert_eq!(job(&r.store, "big").await.uploaded.len(), 1);
        flip(&r, "big", 0).await;
        r.s3.state().refuse_puts_after = false;
        r.state = FilesState::default(); // a restart
        let pass = r.pass(&key).await;
        if !wrong {
            assert_eq!(counts(&pass), (1, 0, 0, 0));
            continue;
        }
        assert_eq!(counts(&pass), (0, 1, 1, 0));
        assert!(r.parts().await.is_empty());
        marked(&r, "big", RETRY_SECS).await;
        assert_eq!(counts(&r.pass(&key).await), (1, 0, 0, 0));
        r.assert_settled().await;
    }
}

/// An upload whose reply was lost is found at the provider, and is what the disk holds; but that
/// isn't what was stored.
#[tokio::test]
async fn an_upload_found_at_the_provider_is_judged_too() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", Standard).await;
    flip(&r, "a", 0).await;
    let lost = job(&r.store, "a").await;
    let (seg, id) = (&lost.segments[0], ObjectId::random());
    let sealed = jkbase_seal::sealed_len(seg.size).unwrap();
    r.store
        .begin_segment_send(&lost, &seg.id, &id.to_hex(), sealed)
        .await
        .unwrap();
    let src = StreamReader::new(r.store.local_source(seg).await.unwrap());
    r.sender
        .send_stream(&key, id, src, seg.size, Encoding::None, FileRole::Part)
        .await
        .unwrap();
    let pass = r.pass(&key).await;
    assert_eq!(pass.resolved.finished, 1);
    assert_eq!(counts(&pass), (0, 1, 1, 0));
    assert!(r.parts().await.is_empty());
    assert_eq!(r.usage().tail.files, 1);
    r.assert_settled().await;
}

/// The tenant replaces or deletes an altered file while it is being sent: it is named no more than
/// if they hadn't, counts as their change, and what they stored instead goes.
#[tokio::test]
async fn an_altered_file_changed_during_its_send_is_never_named() {
    for delete in [false, true] {
        let mut r = rig().await;
        let key = r.confirm_key();
        three_segments(&r).await;
        flip(&r, "big", 0).await;
        let store = r.store.clone();
        let old = job(&store, "big").await;
        let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        r.s3.state().hold_put = Some((arrived.clone(), release.clone()));
        let meddle = async {
            arrived.notified().await;
            if delete {
                store.delete_object("bkt", "big").await.unwrap();
            } else {
                let put = store.put_object("bkt", "big", &b"new"[..], "text/plain", None);
                put.await.unwrap();
            }
            release.notify_one();
        };
        let (pass, ()) = tokio::join!(r.pass(&key), meddle);
        assert_eq!((pass.stale, pass.unreadable, pass.failed), (1, 0, 0));
        assert_eq!(pass.named, u64::from(!delete));
        let parts = r.parts().await;
        assert_eq!(parts.len(), usize::from(!delete));
        assert!(
            old.segments
                .iter()
                .all(|s| parts.iter().all(|p| p.0 != s.id))
        );
        assert_eq!(r.store.waiting_files().await.unwrap().files, 0);
        r.assert_settled().await;
    }
}

/// Nor if every byte of it is off-host by then, where a version read right would be named still, as
/// the newest there is.
#[tokio::test]
async fn an_altered_file_wholly_sent_then_replaced_is_never_named() {
    for wrong in [true, false] {
        let r = rig().await;
        let key = r.confirm_key();
        r.put("a", b"alpha", Standard).await;
        if wrong {
            flip(&r, "a", 0).await;
        }
        let queued = job(&r.store, "a").await;
        let (seg, id) = (&queued.segments[0], ObjectId::random());
        let sealed = jkbase_seal::sealed_len(seg.size).unwrap();
        r.store
            .begin_segment_send(&queued, &seg.id, &id.to_hex(), sealed)
            .await
            .unwrap();
        let (src, md5) = r.store.hashed_source(seg).await.unwrap();
        let src = StreamReader::new(src);
        let f = r
            .sender
            .send_stream(&key, id, src, seg.size, Encoding::None, FileRole::Part)
            .await
            .unwrap();
        r.store
            .finish_segment_send(&seg.id, &sent_segment(&f), md5.await.unwrap())
            .await
            .unwrap();
        let sent = job(&r.store, "a").await;
        r.put("a", b"newer", Standard).await;
        let mut report = SendReport::default();
        let end = send_version(&r.sender, &r.store, &key, sent, &mut report)
            .await
            .unwrap();
        assert_eq!(matches!(end, Sent::Unread(_)), wrong);
        assert_eq!(
            (report.named, r.parts().await.len()),
            match wrong {
                true => (0, 0),
                false => (1, 1),
            }
        );
        assert_eq!(left(&r).await, ["a"], "the newer waits");
    }
}

/// A slow-class file is the mover's: altered or not, no pass takes it, names it or marks it. An
/// empty one, which a pass does take, is checked as any other.
#[tokio::test]
async fn a_slow_class_file_is_not_called_backed_up_here() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("slow", b"cold", Standard).await;
    let was = job(&r.store, "slow").await.segments[0].id.clone();
    assert_eq!(r.pass(&key).await.named, 1);
    let standard = r.parts().await;
    assert_eq!(standard[0].0, was);
    r.put("slow", b"colder", StandardIa).await;
    r.put("empty", b"", StandardIa).await;
    let seg = r.store.next_to_move(None, 9).await.unwrap();
    let seg = seg.iter().find(|j| j.key == "slow").unwrap();
    flip_segment(&r, &seg.segments[0].id);
    assert_eq!(counts(&r.pass(&key).await), (1, 0, 0, 0), "the empty one");
    let parts = r.parts().await;
    assert_eq!(parts.len(), 2);
    assert!(parts.contains(&standard[0]), "the version sent before");
}

/// Nothing recorded tells whether this file is as it was stored: it is sent, and said to be
/// unchecked.
#[tokio::test]
async fn a_file_nothing_can_check_is_sent_and_said_to_be_unchecked() {
    let r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", Standard).await;
    let mut old = job(&r.store, "a").await;
    old.meta.etag = format!("{}-3", old.meta.etag); // three parts in one segment, as layout 1 left
    let mut report = SendReport::default();
    send_version(&r.sender, &r.store, &key, old, &mut report)
        .await
        .unwrap();
    assert_eq!((report.named, report.unchecked), (1, 1));
}

/// The operator is told of altered files apart from unreadable ones, the owner in the list.
#[tokio::test]
async fn altered_files_are_said_to_be() {
    let mut r = rig().await;
    r.svc.backups_on();
    r.confirm_key();
    r.put("a", b"alpha", Standard).await;
    r.put("b", b"beta", Standard).await;
    flip(&r, "a", 0).await;
    std::fs::remove_file(segment_file(
        &r,
        PROJECT,
        &job(&r.store, "b").await.segments[0].id,
    ))
    .unwrap();
    r.round().await;
    let mut reports = WaitingReports::default();
    let now = now_unix();
    let told = reports.report(&r.control, &r.svc, now).await;
    assert_eq!((told[0].1.altered, told[0].1.unreadable), (1, 1));
    let page = r.svc.backup_waiting(PROJECT, None, 9).await.unwrap();
    let said: Vec<_> = page
        .files
        .iter()
        .map(|f| (f.unreadable, f.altered))
        .collect();
    assert_eq!(said, [(true, true), (true, false)]);
}
