//! What an outage costs a project, and uploads that never arrived taken back out of the tail: that
//! nothing locked off-host is uncounted for it (P0-LED-1), whatever arrives late or is cut off.

use super::super::copy_turns::Owner;
use super::super::files_ledger::count_deleted;
use super::super::files_send::crash_tests::{count, held, on_a_runtime, restart};
use super::super::files_send::tests::{PROJECT, Rig, TENANT, rig};
use super::super::files_send::{FilesCtx, SendLimits, SendReport, send_project};
use super::unclear_tests::{in_doubt, pass, pending, unclear};
use super::*;
use jkbase_control::store::{BackupUsage, DEFAULT_QUOTA, LimitLevel, QuotaLimits, Usage};
use jkbase_objectstore::StorageClass::Standard;
use jkbase_storage::slow_remote::fake_s3::Unclear;
use std::collections::BTreeSet;

const HOUR: Duration = Duration::from_secs(60 * 60);

/// As a server looks up, at whatever time it is.
fn soon_after() -> LookUps {
    LookUps {
        landed: HOUR,
        ..LookUps::default()
    }
}

/// `n` files waiting, all of which the owner's limit has room for, but not for them and half as
/// many more.
async fn waiting(n: u64) -> (Rig, DataKey) {
    let r = rig().await;
    let key = r.confirm_key();
    let quota = QuotaLimits {
        max_objects: n * 3 / 4,
        ..DEFAULT_QUOTA
    };
    r.control.set_quota(PROJECT, &quota).unwrap();
    for i in 0..n {
        r.put(&format!("f{i:02}"), b"waiting", Standard).await;
    }
    (r, key)
}

fn standing(u: BackupUsage) -> (Usage, Usage, Usage, LimitLevel) {
    (u.named, u.tail, u.reserved, u.state.level)
}

/// `r`, sent at last, is as one nothing ever failed for.
async fn assert_as_if_nothing_had_happened(r: &Rig, n: u64) {
    let (mut clean, key) = waiting(n).await;
    clean.pass(&key).await;
    // The level follows as the next send asks, or an entry leaves the tail.
    clean.pass(&key).await;
    assert_eq!(standing(r.usage()), standing(clean.usage()));
    assert_eq!((r.versions() as u64, pending(r).await), (n, 0));
    assert_eq!(r.usage().named.files, n);
    r.assert_settled().await;
}

/// While the provider answers nothing and takes nothing, three uploads fail, and nothing more is
/// sent or counted however many passes go by. A day on those are given up, and three more fail.
#[tokio::test]
async fn an_outage_costs_three_uploads() {
    for days in [0, 1] {
        let (mut r, key) = waiting(16).await;
        {
            let mut s = r.s3.state();
            (s.refuse_puts, s.refuse_gets) = (true, true);
        }
        for n in 0..10 {
            let sent = pass(&mut r, &key, soon_after()).await;
            assert_eq!(sent.failed, if n == 0 { 3 } else { 0 });
            assert_eq!((sent.resolved.down, sent.cut), (n > 0, false));
        }
        assert_eq!((r.s3.state().puts, r.usage().tail.files), (3, 3));
        for _ in 0..days {
            let a_day_on = LookUps {
                give_up: Duration::ZERO,
                ..soon_after()
            };
            let sent = pass(&mut r, &key, a_day_on).await;
            assert_eq!((sent.resolved.given_up, sent.tried), (3, 0));
            for _ in 0..5 {
                pass(&mut r, &key, soon_after()).await;
            }
            assert_eq!((r.s3.state().puts, r.usage().tail.files), (6, 6));
        }
        {
            let mut s = r.s3.state();
            (s.refuse_puts, s.refuse_gets) = (false, false);
        }
        // Whatever the provider clearly hasn't got holds up no other file.
        let sent = pass(&mut r, &key, soon_after()).await;
        assert_eq!((sent.resolved.awaited, sent.named), (3, 13));
        assert_eq!(
            sent.held_up(),
            None,
            "the provider is back: nothing fails now"
        );
        let sent = r.pass(&key).await;
        assert_eq!((sent.resolved.abandoned, sent.named), (3, 3));
        if days == 0 {
            assert_as_if_nothing_had_happened(&r, 16).await;
        } else {
            assert_eq!(r.usage().tail.files, 3, "never told of");
        }
    }
}

/// While it answers but takes nothing, a pass tries one upload, and what failed leaves the tail once
/// it is sure not to have landed.
#[tokio::test]
async fn a_provider_that_takes_nothing_fills_no_limit() {
    let (mut r, key) = waiting(16).await;
    r.s3.state().refuse_puts = true;
    for n in 0..10 {
        let sent = pass(&mut r, &key, soon_after()).await;
        assert_eq!(sent.failed, if n == 0 { 3 } else { 1 });
        assert_eq!(r.usage().tail.files, 3 + n);
    }
    // An hour a pass.
    for _ in 0..10 {
        let sent = r.pass(&key).await;
        assert_eq!((sent.failed, sent.refused), (3, None));
        assert_eq!((pending(&r).await, r.usage().tail.files), (3, 3));
    }
    r.s3.state().refuse_puts = false;
    let sent = r.pass(&key).await;
    assert_eq!((sent.resolved.abandoned, sent.named), (3, 16));
    assert_as_if_nothing_had_happened(&r, 16).await;
}

/// An upload that failed here and that the provider has none of yet, but which lands after all: it
/// is counted all the while, its file isn't sent again, and it is named.
#[tokio::test]
async fn an_upload_that_lands_late_is_counted_and_named() {
    let (mut r, key) = waiting(2).await;
    r.control.set_quota(PROJECT, &DEFAULT_QUOTA).unwrap(); // counted twice for a while
    r.s3.state().refuse_puts = true;
    pass(&mut r, &key, soon_after()).await;
    r.s3.state().refuse_puts = false;
    for _ in 0..2 {
        let sent = pass(&mut r, &key, soon_after()).await;
        assert_eq!((sent.resolved.awaited, sent.resolved.abandoned), (2, 0));
        assert_eq!((sent.tried, r.usage().tail.files), (0, 2));
    }
    let late = r.store.pending_sends(None, 1).await.unwrap().remove(0);
    let seg = late.live.unwrap();
    let src = StreamReader::new(r.store.local_source(&seg).await.unwrap());
    let id = ObjectId::from_hex(&late.file_id).unwrap();
    let put = r
        .sender
        .send_stream(&key, id, src, seg.size, Encoding::None, FileRole::Part);
    put.await.unwrap();
    // Even with the hour over.
    let sent = r.pass(&key).await;
    let found = sent.resolved;
    assert_eq!((found.finished, found.abandoned, sent.files), (1, 1, 1));
    assert_eq!((r.versions(), r.usage().named.files), (2, 2));
    assert_eq!(
        r.usage().tail.files,
        1,
        "the late one's, until its lock ends"
    );
}

/// The time runs from the provider's first answer to this process, not from the upload's start: one
/// may have ended just now.
#[tokio::test]
async fn one_answer_after_a_restart_takes_nothing_back() {
    let (mut r, key) = waiting(2).await;
    r.s3.state().refuse_puts = true;
    pass(&mut r, &key, soon_after()).await;
    let look = LookUps {
        landed: Duration::from_nanos(1),
        ..LookUps::default()
    };
    for _ in 0..2 {
        r.state = Default::default();
        let found = pass(&mut r, &key, look).await.resolved;
        assert_eq!((found.awaited, found.abandoned), (2, 0));
        assert_eq!(r.usage().tail.files, 2);
    }
    let found = pass(&mut r, &key, look).await.resolved;
    assert_eq!((found.awaited, found.abandoned), (0, 2));
}

/// Nor does the first unclear answer give an upload up, however long ago it was begun.
#[tokio::test]
async fn one_unclear_answer_gives_nothing_up() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 1, true).await;
    unclear(&r, &objects, Unclear::Refused);
    let look = LookUps {
        give_up: Duration::from_nanos(1),
        ..LookUps::default()
    };
    assert_eq!(pass(&mut r, &key, look).await.resolved.given_up, 0);
    // A clear answer in between begins it again.
    r.s3.state().unclear.clear();
    let put = r.s3.state().objects.remove(&objects[0]).unwrap();
    let absent = LookUps {
        landed: HOUR,
        ..look
    };
    assert_eq!(pass(&mut r, &key, absent).await.resolved.awaited, 1);
    r.s3.state().objects.insert(objects[0].clone(), put);
    unclear(&r, &objects, Unclear::Refused);
    assert_eq!(pass(&mut r, &key, look).await.resolved.given_up, 0);
    assert_eq!(pass(&mut r, &key, look).await.resolved.given_up, 1);
}

/// Only an upload really asked for is given up.
#[tokio::test]
async fn an_upload_not_asked_for_is_not_given_up() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 5, true).await;
    unclear(&r, &objects, Unclear::Refused);
    let look = LookUps {
        give_up: Duration::ZERO,
        ..LookUps::default()
    };
    let found = pass(&mut r, &key, look).await.resolved;
    assert_eq!((found.unclear, found.given_up), (5, 3));
    assert_eq!(pending(&r).await, 2);
}

/// Three the provider never tells of don't hide those after them, nor, once they are at the end,
/// those before; and it is still taken for down when a pass begins past most of them.
#[tokio::test]
async fn look_ups_go_on_after_the_last_one_asked_for() {
    for (first, files) in [(0, 64), (5, 64), (0, 8), (0, 4)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        in_doubt(&r, &key, 8, true).await;
        let journal = r.store.pending_sends(None, 99).await.unwrap();
        let ids = journal.iter().map(|p| format!("o/{}", p.file_id));
        let mute: Vec<_> = ids.skip(first).take(3).collect();
        unclear(&r, &mute, Unclear::Refused);
        r.put("new", b"new", Standard).await;
        let look = LookUps {
            files,
            ..LookUps::default()
        };
        let mut finished = 0;
        for _ in 0..4 {
            finished += pass(&mut r, &key, look).await.resolved.finished;
        }
        assert_eq!(finished, 5, "after {first}, {files} a pass");
        for _ in 0..4 {
            let sent = pass(&mut r, &key, LookUps::default()).await;
            assert_eq!((sent.resolved.down, sent.tried), (true, 0));
        }
    }
}

/// The first walk is to count what a crash left, so it goes on past those it didn't ask for.
#[tokio::test]
async fn a_first_walk_counts_a_whole_batch_a_pass() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let objects = in_doubt(&r, &key, 12, true).await;
    unclear(&r, &objects, Unclear::Refused);
    let look = LookUps {
        files: 4,
        ..LookUps::default()
    };
    for counted in [4, 8, 12] {
        pass(&mut r, &key, look).await;
        assert_eq!(r.usage().tail.files, counted);
    }
}

/// A round that only finds the provider down doesn't forgive an owner whose turn ran over.
#[tokio::test]
async fn an_outage_forgives_no_turns() {
    for (hangs, owes) in [(3, true), (0, false)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        let objects = in_doubt(&r, &key, 3, true).await;
        unclear(&r, &objects[..hangs], Unclear::Hangs);
        let limits = SendLimits {
            look: LookUps {
                answer: Duration::from_millis(20),
                ..LookUps::default()
            },
            wall: Duration::from_millis(1),
            ..SendLimits::default()
        };
        r.round_with(limits).await;
        let owner = Owner::Tenant(TENANT.to_string());
        assert_eq!(!r.state.turns.visit(&owner), owes);
    }
}

/// A work dir that fails says nothing of the provider: it isn't taken for down, nor is anything
/// given up.
#[tokio::test]
async fn a_failing_work_dir_is_not_the_providers_fault() {
    let mut r = rig().await;
    let key = r.confirm_key();
    in_doubt(&r, &key, 5, true).await;
    let (work, away) = (r._dir.path().join("work"), r._dir.path().join("away"));
    std::fs::rename(&work, &away).unwrap();
    let look = LookUps {
        give_up: Duration::ZERO,
        ..LookUps::default()
    };
    let found = pass(&mut r, &key, look).await.resolved;
    assert_eq!((found.unclear, found.vain), (5, 0));
    assert_eq!((found.down, found.given_up), (false, 0));
    assert_eq!(r.usage().tail.files, 5, "counted all the same");
    std::fs::rename(&away, &work).unwrap();
    assert_eq!(r.pass(&key).await.resolved.finished, 5);
}

/// What is there but not yet checked is no reason to put off asking for the others: only bytes
/// read count.
#[tokio::test]
async fn uploads_that_never_arrived_take_no_bytes() {
    let mut r = rig().await;
    let key = r.confirm_key();
    in_doubt(&r, &key, 6, false).await;
    let look = LookUps {
        bytes: 0,
        ..LookUps::default()
    };
    let sent = pass(&mut r, &key, look).await;
    assert_eq!(
        (sent.resolved.abandoned, sent.cut, sent.named),
        (6, false, 6)
    );
}

async fn try_pass(r: &mut Rig, key: &DataKey, landed: Duration) -> Result<SendReport> {
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let look = LookUps {
        landed,
        ..LookUps::default()
    };
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits {
            look,
            ..SendLimits::default()
        },
        file_charge: 0,
    };
    send_project(ctx, &r.svc, &r.store, &inc, key, &gate, &mut r.state).await
}

/// A crash at each commit of the pass that takes uploads back and sends their files again: whatever
/// is journalled then is counted again before anything is sent, and in the end all is as if the
/// uploads had never failed.
#[test]
fn a_crash_while_taking_back_loses_and_repeats_nothing() {
    let failed = || async {
        let (mut r, key) = waiting(3).await;
        // One that arrived is counted twice for a while.
        r.control.set_quota(PROJECT, &DEFAULT_QUOTA).unwrap();
        r.s3.state().refuse_puts = true;
        try_pass(&mut r, &key, HOUR).await.unwrap();
        r.s3.state().refuse_puts = false;
        assert_eq!((pending(&r).await, r.usage().tail.files), (3, 3));
        (r, key)
    };
    let all = on_a_runtime(async {
        let (mut r, key) = failed().await;
        let made = count(&r, u64::MAX, usize::MAX);
        try_pass(&mut r, &key, Duration::ZERO).await.unwrap();
        let (index, ledger) = made.both();
        index + ledger
    });
    assert!(all >= 2 + 4, "{all}");
    for n in 0..all {
        on_a_runtime(async {
            let (mut r, key) = failed().await;
            count(&r, n, usize::MAX);
            let _ = try_pass(&mut r, &key, Duration::ZERO).await;
            let u = r.usage();
            let counted = u.named.plus(u.tail).plus(u.reserved);
            let locked: BTreeSet<_> = held(&r).into_iter().collect();
            let bytes: u64 = locked.iter().map(|f| f.1).sum();
            assert!(counted.bytes >= bytes, "{n}: {counted:?}, {locked:?}");

            let mut r = restart(r);
            r.control.reset_backup_reservations().unwrap();
            // Whatever a crash left journalled is counted, once.
            try_pass(&mut r, &key, HOUR).await.unwrap();
            let left = pending(&r).await as u64;
            assert!(r.usage().tail.files >= left, "{n}");
            r.pass(&key).await;
            r.pass(&key).await;
            let u = r.usage();
            assert_eq!((u.named.files, pending(&r).await), (3, 0), "{n}");
            assert_eq!(r.versions(), 3, "{n}");
            // Only one that arrived is counted besides, until its lock ends.
            assert!(u.tail.files <= locked.len() as u64, "{n}");
            r.assert_settled().await;
        });
    }
}

/// A project deleted with uploads in doubt: they stay counted for its owner, once. Taken back under
/// its tombstone they leave that owner's tail; with the tombstone gone nothing is touched, and the
/// rows stay.
#[tokio::test]
async fn a_deleted_projects_uploads_leave_its_owners_tail() {
    let (mut r, key) = waiting(2).await;
    r.s3.state().refuse_puts = true;
    pass(&mut r, &key, soon_after()).await;
    let (inc, mut doubts) = (r.inc(), Doubts::default());
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    count_deleted(&r.control, &r.store, PROJECT, now_unix())
        .await
        .unwrap();
    assert_eq!(r.usage().tail.files, 2);
    let from = (&r.control, &r.sender, soon_after());
    let found = resolve(from, &r.store, &inc, &key, &mut doubts).await;
    assert_eq!(found.unwrap().awaited, 2);

    let from = (&r.control, &r.sender, LookUps::default());
    let one = LookUps {
        files: 1,
        ..LookUps::default()
    };
    let first = (&r.control, &r.sender, one);
    let found = resolve(first, &r.store, &inc, &key, &mut Doubts::default()).await;
    assert_eq!(found.unwrap().abandoned, 1);
    assert_eq!((r.usage().tail.files, pending(&r).await), (1, 1));

    r.control.clear_project_tombstone(PROJECT).unwrap();
    r.add_project(PROJECT, "another-owner");
    let found = resolve(from, &r.store, &inc, &key, &mut doubts).await;
    assert!(found.is_err());
    assert_eq!((r.usage().tail.files, pending(&r).await), (1, 1));
}
