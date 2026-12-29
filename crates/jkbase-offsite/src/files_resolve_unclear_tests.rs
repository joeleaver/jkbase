//! Uploads the provider gives no clear answer for: none is ever recorded, none holds up another
//! file or project, and a pass asks for so many at most.

use super::super::files_ledger_tests::three_segments;
use super::super::files_send::tests::{PROJECT, Rig, TENANT, rig};
use super::super::files_send::unreadable_tests::{job, left};
use super::super::files_send::{FilesCtx, FilesState, SendLimits, SendReport, send_project};
use super::tests::upload_unrecorded;
use super::*;
use jkbase_common::backup::WaitingWhy;
use jkbase_objectstore::StorageClass::Standard;
use jkbase_seal::sealed_len;
use jkbase_storage::slow_remote::fake_s3::Unclear;
use std::collections::BTreeSet;

/// Only while the provider never answers: any other, however busy this machine, has to be in time.
const SOON: Duration = Duration::from_millis(100);

fn asking(look: LookUps) -> SendLimits {
    SendLimits {
        look,
        ..SendLimits::default()
    }
}

fn soon() -> LookUps {
    LookUps {
        answer: SOON,
        ..LookUps::default()
    }
}

pub(super) async fn pass(r: &mut Rig, key: &DataKey, look: LookUps) -> SendReport {
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: asking(look),
        file_charge: 0,
    };
    send_project(ctx, &r.svc, &r.store, &inc, key, &gate, &mut r.state)
        .await
        .unwrap()
}

/// `n` files, each with its upload journalled and `arrived` or not, as a dead sender leaves a
/// group.
pub(super) async fn in_doubt(r: &Rig, key: &DataKey, n: usize, arrived: bool) -> Vec<String> {
    let mut objects = Vec::new();
    for i in 0..n {
        let name = format!("d{i:02}");
        r.put(&name, b"in doubt", Standard).await;
        let (job, id) = (job(&r.store, &name).await, ObjectId::random());
        if arrived {
            upload_unrecorded(r, key, &job, id).await;
        } else {
            let sealed = sealed_len(8).unwrap();
            r.store
                .begin_segment_send(&job, &job.segments[0].id, &id.to_hex(), sealed)
                .await
                .unwrap();
        }
        objects.push(format!("o/{}", id.to_hex()));
    }
    objects
}

pub(super) fn unclear(r: &Rig, objects: &[String], how: Unclear) {
    let mut s = r.s3.state();
    s.unclear = objects.iter().map(|o| (o.clone(), how)).collect();
}

pub(super) async fn pending(r: &Rig) -> usize {
    r.store.pending_sends(None, 999).await.unwrap().len()
}

/// An upload that arrived, asked for in vain in each way there is: it is counted, not recorded, and
/// its file waits while another is sent. Asked again it is counted no second time, and once the
/// provider tells, it is named, not sent again.
#[tokio::test]
async fn no_clear_answer_records_nothing() {
    asked_in_vain(&[Unclear::Hangs, Unclear::Refused, Unclear::Unread]).await;
}

/// By itself, as the client asks again for it, with waits between.
#[tokio::test]
async fn an_answer_cut_short_records_nothing() {
    asked_in_vain(&[Unclear::CutShort]).await;
}

async fn asked_in_vain(hows: &[Unclear]) {
    for &how in hows {
        let look = match how {
            Unclear::Hangs | Unclear::Unread => soon(),
            Unclear::Refused | Unclear::CutShort => LookUps::default(), // an error, not a wait
        };
        let mut r = rig().await;
        let key = r.confirm_key();
        let objects = in_doubt(&r, &key, 1, true).await;
        r.put("other", b"fine", Standard).await;
        unclear(&r, &objects, how);
        for again in [false, true] {
            let sent = pass(&mut r, &key, look).await;
            let found = sent.resolved;
            assert_eq!(
                (
                    found.unclear,
                    found.finished,
                    found.abandoned,
                    found.counted
                ),
                (1, 0, 0, 0),
                "{how:?}"
            );
            assert_eq!((sent.named, sent.failed), (u64::from(!again), 0), "{how:?}");
            assert_eq!(sent.held_up(), Some(WaitingWhy::SendingFailing));
            assert_eq!(left(&r).await, ["d00"], "{how:?}");
            assert_eq!(pending(&r).await, 1);
            let u = r.usage();
            let counted = (u.named.files, u.tail.files, u.reserved.files);
            assert_eq!(counted, (1, 1, 0), "{how:?}");
        }
        r.s3.state().unclear.clear();
        let sent = pass(&mut r, &key, LookUps::default()).await;
        assert_eq!((sent.resolved.finished, sent.named, sent.files), (1, 1, 0));
        assert_eq!((r.versions(), r.usage().tail.files), (2, 1), "{how:?}");
        r.assert_settled().await;
    }
}

/// A file cut short at the provider, which is a clear answer: it is counted as it is there, never
/// named, and the version goes again.
#[tokio::test]
async fn an_upload_of_another_size_is_not_recorded() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 1, true).await;
    let size = {
        let mut s = r.s3.state();
        let data = s.objects.get_mut(&objects[0]).unwrap()[0].data.as_mut();
        let data = data.unwrap();
        *data = data[..data.len() - 1].to_vec();
        data.len() as u64
    };
    let sent = r.pass(&key).await;
    assert_eq!((sent.resolved.counted, sent.named, sent.files), (1, 1, 1));
    assert_eq!(r.usage().tail.bytes, size);
    assert_ne!(format!("o/{}", r.parts().await[0].1), objects[0]);
}

/// A version some of whose segments are in doubt waits whole: none of the others goes twice.
#[tokio::test]
async fn a_version_in_doubt_waits_whole() {
    let mut r = rig().await;
    let key = r.confirm_key();
    three_segments(&r).await;
    let job = r.store.next_backup_batch(1).await.unwrap().remove(0);
    let id = ObjectId::random();
    upload_unrecorded(&r, &key, &job, id).await;
    unclear(&r, &[format!("o/{}", id.to_hex())], Unclear::Refused);
    let sent = r.pass(&key).await;
    assert_eq!((sent.tried, sent.resolved.unclear), (0, 1));
    r.s3.state().unclear.clear();
    let sent = r.pass(&key).await;
    assert_eq!((sent.named, sent.files, r.versions()), (1, 2, 3));
}

/// A provider that answers nothing is asked three times a pass, not once for each upload; the rest
/// are counted all the same, and nothing new is sent. One that answers one of three in vain has as
/// many failures left before the pass ends.
#[tokio::test]
async fn a_provider_that_answers_nothing_is_asked_little() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 9, true).await;
    unclear(&r, &objects, Unclear::Hangs);
    r.put("x0", b"fine", Standard).await;
    r.put("x1", b"fine", Standard).await;
    let sent = pass(&mut r, &key, soon()).await;
    assert_eq!((sent.resolved.unclear, sent.resolved.down), (9, true));
    assert_eq!(
        r.usage().tail.files,
        9,
        "all counted before anything is sent"
    );
    assert_eq!((sent.tried, sent.cut), (0, false));
    assert_eq!(r.s3.state().gets, 3);

    r.s3.state().unclear.clear();
    let journal = r.store.pending_sends(None, 9).await.unwrap();
    let last = format!("o/{}", journal[8].file_id);
    unclear(&r, &[last], Unclear::Refused);
    r.state = FilesState::default();
    r.put("x2", b"fine", Standard).await;
    r.s3.state().refuse_puts = true;
    let sent = pass(&mut r, &key, LookUps::default()).await;
    assert_eq!((sent.resolved.finished, sent.resolved.vain), (8, 1));
    assert_eq!((sent.failed, sent.named), (2, 8));
}

/// A pass looks up so many files, so many bytes, or for so long, and at least one: an incarnation's
/// first sends nothing before the journal's end, and the next goes on where it stopped.
#[tokio::test]
async fn a_pass_looks_up_a_bounded_part() {
    let one = sealed_len(8).unwrap();
    let files = LookUps {
        files: 4,
        ..LookUps::default()
    };
    let bytes = LookUps {
        bytes: 4 * one + 1,
        ..LookUps::default()
    };
    let wall = LookUps {
        wall: Duration::ZERO,
        ..LookUps::default()
    };
    let tiny = LookUps {
        bytes: 0,
        ..LookUps::default()
    };
    for (look, each, passes) in [(files, 4, 3), (bytes, 4, 3), (wall, 1, 10), (tiny, 1, 10)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        in_doubt(&r, &key, 10, true).await;
        r.put("other", b"fine", Standard).await;
        let mut left = 10;
        for n in 1..=passes {
            let sent = pass(&mut r, &key, look).await;
            let found = sent.resolved.finished;
            left -= found;
            if n < passes {
                assert_eq!((found, sent.cut, sent.tried), (each, true, 0), "{look:?}");
            } else {
                assert_eq!((left, sent.named, sent.cut), (0, 11, false), "{look:?}");
            }
        }
        assert_eq!(r.versions(), 11, "nothing twice");
        r.assert_settled().await;
    }
}

/// Once the first pass has been through the journal, what is still in doubt holds up nothing,
/// though a pass looks up only a part of it.
#[tokio::test]
async fn uploads_in_doubt_hold_up_nothing_later() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 5, true).await;
    unclear(&r, &objects, Unclear::Refused);
    let look = LookUps {
        files: 2,
        ..LookUps::default()
    };
    // Two, two, then one, and the sending begins.
    for tried in [0, 0, 0] {
        assert_eq!(pass(&mut r, &key, look).await.tried, tried);
    }
    r.put("new", b"fine", Standard).await;
    let sent = pass(&mut r, &key, look).await;
    assert_eq!((sent.resolved.unclear, sent.resolved.more), (2, true));
    assert_eq!((sent.named, sent.failed), (1, 0));
    assert_eq!((pending(&r).await, r.usage().tail.files), (5, 5));

    // Three in vain and rows left over: the provider is down, so no further pass this round.
    let sent = pass(&mut r, &key, LookUps { files: 3, ..look }).await;
    let found = sent.resolved;
    assert_eq!((found.down, found.more, sent.cut), (true, true, false));
}

/// While what a crash left is swept, a page a pass, nothing is asked for again.
#[tokio::test]
async fn a_sweep_under_way_asks_for_nothing() {
    let mut r = rig().await;
    let key = r.confirm_key();
    for k in ["a", "b", "c"] {
        r.put(k, b"fine", Standard).await;
    }
    assert_eq!(r.pass(&key).await.named, 3);
    let objects = in_doubt(&r, &key, 1, true).await;
    unclear(&r, &objects, Unclear::Refused);
    r.state = FilesState::default();
    let before = r.s3.state().heads;
    let limits = SendLimits {
        wall: Duration::ZERO,
        sweep: 1,
        ..SendLimits::default()
    };
    for n in 0..2 {
        let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
        let ctx = FilesCtx {
            control: &r.control,
            sender: &r.sender,
            limits,
            file_charge: 0,
        };
        let sent = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut r.state).await;
        let sent = sent.unwrap();
        assert_eq!((sent.cut, sent.resolved.unclear), (true, 1 - n));
        assert_eq!(r.s3.state().heads, before + 1);
    }
}

/// The first walk of a journal none of which gets an answer ends too: every upload counted, then
/// another project's files sent, in one round. This one's new file waits for the provider.
#[tokio::test]
async fn a_stuck_provider_does_not_stop_a_project_for_good() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 7, true).await;
    unclear(&r, &objects, Unclear::Refused);
    r.put("new", b"fine", Standard).await;
    // And another project, after it.
    let other = r.project("q-other", TENANT).await;
    other
        .put_object("bkt", "k", &b"theirs"[..], "text/plain", None)
        .await
        .unwrap();
    let generation = r.control.project_generation("q-other").unwrap().unwrap();
    r.control
        .ensure_project_data_key("q-other", &generation, &r.keys.host_key, &r.keys.recovery)
        .unwrap();
    let keys = r.control.pending_project_data_keys().unwrap();
    r.control.confirm_project_data_keys(&keys).unwrap();
    let look = LookUps {
        files: 3,
        ..LookUps::default()
    };
    r.round_with(asking(look)).await;
    assert_eq!(left(&r).await.len(), 8, "the new one too");
    assert_eq!((r.usage().tail.files, pending(&r).await), (7, 7));
    assert_eq!(other.backup_named().await.unwrap().1, 1);
}

/// In doubt for longer than it may be, an upload is given up: counted, and its file sent under a
/// new id, once the provider was asked again.
#[tokio::test]
async fn an_upload_long_in_doubt_is_sent_again() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 2, true).await;
    unclear(&r, &objects[..1], Unclear::Refused);
    let look = LookUps {
        give_up: Duration::ZERO,
        ..LookUps::default()
    };
    let sent = pass(&mut r, &key, look).await;
    let found = sent.resolved;
    assert_eq!((found.finished, found.unclear, found.given_up), (1, 1, 1));
    assert_eq!((sent.named, sent.files), (2, 1));
    let ids: BTreeSet<_> = r.parts().await.into_iter().map(|p| p.1).collect();
    assert!(!ids.contains(objects[0].strip_prefix("o/").unwrap()));
    assert!(ids.contains(objects[1].strip_prefix("o/").unwrap()));
    assert_eq!(pending(&r).await, 0);
    r.assert_settled().await;
}

/// A restart in the middle of the walk begins it afresh, and counts nothing twice.
#[tokio::test]
async fn a_walk_cut_off_begins_again() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 5, false).await;
    unclear(&r, &objects, Unclear::Refused);
    let look = LookUps {
        files: 2,
        ..LookUps::default()
    };
    pass(&mut r, &key, look).await;
    assert_eq!(r.usage().tail.files, 2);
    r.state = FilesState::default();
    r.s3.state().unclear.clear();
    let sent = r.pass(&key).await;
    assert_eq!((sent.resolved.abandoned, sent.named), (5, 5));
    assert_eq!(r.usage().tail.files, 0, "none had arrived");
    r.assert_settled().await;
}
