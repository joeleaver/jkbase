//! Small files sent together: that they end as they would one by one, whatever happens to one of
//! them or to all, and what they cost. The rig is `files_send_tests`'.

use super::super::files_resolve::LookUps;
use super::super::files_send::charge_tests::limited;
use super::super::files_send::crash_tests::{
    assert_held, count, crash_everywhere, held, on_a_runtime, put_two_segments, restart, try_round,
    two_segments,
};
use super::super::files_send::tests::{PROJECT, Rig, rig, with_held_put};
use super::super::files_send::unreadable_tests::{Damage, damage, job, left};
use super::super::files_send::{FilesCtx, SendLimits, SendReport, send_project};
use super::super::send_version::RETRY_SECS;
use super::*;
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::{ReadFault, StorageClass::Standard};
use jkbase_seal::{DataKey, sealed_len};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::Notify;

async fn put(r: &Rig, n: std::ops::Range<usize>) {
    for i in n {
        r.put(
            &format!("k{i:02}"),
            format!("file {i:02}").as_bytes(),
            Standard,
        )
        .await;
    }
}

async fn pass_with(r: &mut Rig, key: &DataKey, limits: SendLimits) -> Result<SendReport> {
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits,
        file_charge: 0,
    };
    send_project(ctx, &r.svc, &r.store, &inc, key, &gate, &mut r.state).await
}

/// The keys of the files whose version is named, by the segments an index copy names.
async fn named(r: &Rig) -> usize {
    r.parts().await.len()
}

async fn small(n: usize) -> Rig {
    let r = rig().await;
    r.confirm_key();
    put(&r, 0..n).await;
    r
}

#[test]
fn a_crash_at_any_commit_of_a_group_loses_and_repeats_nothing() {
    // The start's reset, first named total, then four a group.
    let start = crash_everywhere(|| Box::pin(small(1))) - 4;
    assert_eq!(crash_everywhere(|| Box::pin(small(2))), start + 4);
    assert_eq!(crash_everywhere(|| Box::pin(small(16))), start + 4);
    assert_eq!(crash_everywhere(|| Box::pin(small(19))), start + 8);
}

/// A large file among small ones: they go before and after it, in their order.
#[test]
fn a_crash_at_any_commit_of_a_mixed_queue_loses_and_repeats_nothing() {
    crash_everywhere(|| {
        Box::pin(async {
            let r = two_segments().await;
            put(&r, 0..3).await;
            r.put("large", &vec![7; GROUP_BYTES as usize], Standard)
                .await;
            put(&r, 3..5).await;
            // One is replaced while it waits, one never seen again.
            r.put("k01", b"again", Standard).await;
            r.store.delete_object("bkt", "k03").await.unwrap();
            r
        })
    });
}

/// The server dies again and again, each time a commit further on, some uploads having arrived
/// each time: nothing is lost, and nothing named twice.
#[test]
fn repeated_crashes_lose_nothing() {
    on_a_runtime(async {
        let mut r = small(20).await;
        for n in 1..14 {
            count(&r, n, n as usize % 4);
            try_round(&mut r).await;
            r = restart(r);
            assert_held(&r, &format!("crash {n}")).await;
        }
        r.round().await;
        r.assert_settled().await;
        let (u, off_host) = (r.usage(), held(&r));
        let locked: u64 = off_host.iter().map(|(_, bytes)| bytes).sum();
        assert!(u.named.plus(u.tail).bytes >= locked);
        assert!(left(&r).await.is_empty());
        assert_eq!(named(&r).await, 20);
        assert_eq!(r.versions(), 20, "what arrived was found, none sent twice");
    });
}

/// Files of every kind end the same sent together as one by one.
#[tokio::test]
async fn a_group_ends_as_its_files_do_one_by_one() {
    let mut ends = Vec::new();
    for versions in [1_000, 1] {
        let mut r = small(9).await;
        r.round().await;
        put(&r, 5..12).await; // the first four replace
        damage(&r, "k06", Damage::Cut).await;
        let bad = job(&r.store, "k07").await;
        let eio = ReadFault::Read(libc::EIO); // opens well
        r.store.set_read_fault(&bad.segments[0].id, Some(eio));
        r.store.delete_object("bkt", "k09").await.unwrap();
        r.put("empty", b"", Standard).await;
        let limits = SendLimits {
            versions,
            ..SendLimits::default()
        };
        r.round_with(limits).await;
        r.assert_settled().await;
        let waiting = r.store.waiting_files().await.unwrap();
        let u = r.usage();
        let sizes: Vec<_> = {
            let mut v: Vec<_> = r
                .view()
                .await
                .iter()
                .map(|p| p.sent.data_sha256.clone())
                .collect();
            v.sort();
            v
        };
        let journalled = r.store.pending_sends(None, 99).await.unwrap().len();
        ends.push((
            left(&r).await,
            waiting.unreadable,
            (u.named, u.tail, u.reserved),
            sizes,
            r.versions(),
            journalled,
        ));
    }
    assert_eq!(ends[0].0, ["k06", "k07"]);
    assert_eq!(ends[0], ends[1]);
}

/// Together up to [`GROUP_FILES`] and [`GROUP_BYTES`], oldest first: one too large, of several
/// segments, or that doesn't open, ends a group and goes in its place.
#[tokio::test]
async fn a_group_keeps_to_its_bounds_and_the_order() {
    let r = small(0).await;
    let fits = |n: u64| (GROUP_BYTES / n - 2_000) as usize; // sealing adds 16 bytes per 64 KB
    r.put("half", &vec![1; fits(2)], Standard).await;
    r.put("other", &vec![2; fits(2)], Standard).await;
    r.put("one", &[4; 5_000], Standard).await;
    r.put("large", &vec![3; GROUP_BYTES as usize], Standard)
        .await;
    put_two_segments(&r).await;
    put(&r, 0..20).await;
    r.put("bad", b"x", Standard).await;
    r.put("last", b"x", Standard).await;
    damage(&r, "bad", Damage::Cut).await;
    let mut r = r;
    let (key, inc, gate) = (
        r.confirm_key(),
        r.inc(),
        r.gates.try_enter(PROJECT).unwrap(),
    );
    let queue = r.store.next_backup_batch(99).await.unwrap();
    let keys: Vec<_> = queue.iter().map(|j| j.key.clone()).collect();
    assert_eq!(keys[..6], ["half", "other", "one", "large", "big", "k00"]);
    let mut queue: VecDeque<_> = queue.into();
    let mut groups = Vec::new();
    let retries = super::super::send_version::Retries::due(&r.store, 1, Duration::ZERO);
    let retries = retries.await.unwrap();
    let mut pass = Pass {
        ctx: FilesCtx {
            control: &r.control,
            sender: &r.sender,
            limits: SendLimits::default(),
            file_charge: 0,
        },
        svc: &r.svc,
        store: &r.store,
        inc: &inc,
        key: &key,
        gate: &gate,
        state: &mut r.state,
        report: SendReport::default(),
        began: tokio::time::Instant::now(),
        in_a_row: 0,
        retries,
    };
    while !queue.is_empty() {
        let n = pass.together(&mut queue).await;
        queue.drain(..n.max(1));
        groups.push(n);
    }
    // half + other are at the bound; "one" is too much; the large and the big one alone; 20; "bad" alone.
    assert_eq!(groups, [2, 1, 0, 0, 16, 4, 0, 1]);
    // No more than the turn has left.
    pass.report.tried = pass.ctx.limits.versions - 3;
    let mut queue: VecDeque<_> = r.store.next_backup_batch(99).await.unwrap().into();
    queue.drain(..5);
    assert_eq!(pass.together(&mut queue).await, 3);
}

/// The provider fails halfway: what arrived is named, three failures in a row end the group, and
/// those it didn't reach leave nothing behind. The next pass sends the rest.
#[tokio::test]
async fn a_provider_failing_halfway_ends_the_group() {
    let mut r = small(10).await;
    let key = r.confirm_key();
    {
        let mut s = r.s3.state();
        (s.puts_allowed, s.refuse_puts_after) = (2, true);
    }
    let sent = r.pass(&key).await;
    assert_eq!((sent.tried, sent.named, sent.failed), (5, 2, 3));
    assert_eq!(r.s3.state().puts, 5);
    assert_eq!(r.store.pending_sends(None, 99).await.unwrap().len(), 3);
    let u = r.usage();
    assert_eq!((u.named.files, u.tail.files, u.reserved.files), (2, 3, 0));
    r.s3.state().refuse_puts_after = false;
    let sent = r.pass(&key).await;
    assert_eq!((sent.resolved.abandoned, sent.named), (3, 8));
    assert_eq!(r.versions(), 10);
    r.assert_settled().await;
}

/// The turn's time runs out during one upload: that one is named, no other begins, and the rest go
/// in the next turn.
#[tokio::test]
async fn a_group_begins_no_upload_past_its_time() {
    let mut r = small(6).await;
    let key = r.confirm_key();
    let limits = SendLimits {
        wall: Duration::from_secs(60),
        ..SendLimits::default()
    };
    let s3 = r.s3.state.clone();
    let late = {
        let fake = &r.s3;
        let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
        let ctx = FilesCtx {
            control: &r.control,
            sender: &r.sender,
            limits,
            file_charge: 0,
        };
        let work = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut r.state);
        with_held_put(fake, 2, limits.wall, work).await.unwrap()
    };
    assert_eq!((late.named, late.tried, late.failed), (3, 3, 0));
    assert!(late.cut);
    assert_eq!(s3.lock().unwrap().puts, 3);
    assert!(r.store.pending_sends(None, 99).await.unwrap().is_empty());
    r.assert_settled().await;
    let next = pass_with(&mut r, &key, limits).await.unwrap();
    assert_eq!((next.named, next.cut), (3, false));
}

/// Hold the group's upload after `pass` more, run `meddle` meanwhile, and let it go on.
async fn meddled<F: Future<Output = ()>>(
    r: &mut Rig,
    pass: usize,
    meddle: impl FnOnce(Arc<jkbase_objectstore::ObjectStore>) -> F,
) -> SendReport {
    let key = r.confirm_key();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = r.s3.state();
        s.puts_allowed = s.puts + pass;
        s.hold_put = Some((arrived.clone(), release.clone()));
    }
    let store = r.store.clone();
    let meddler = async {
        arrived.notified().await;
        meddle(store).await;
        release.notify_one();
    };
    let (sent, ()) = tokio::join!(pass_with(r, &key, SendLimits::default()), meddler);
    sent.unwrap()
}

/// A tenant's changes to three of a group during its third upload: the one sent and overwritten is
/// named, then its newer version is; the one sent and deleted is never named but counted; the one
/// still to go is gone. The others are none the worse.
#[tokio::test]
async fn a_change_to_one_file_leaves_the_others_alone() {
    let mut r = small(6).await;
    let sent = meddled(&mut r, 2, |s| async move {
        s.put_object("bkt", "k00", &b"newer"[..], "text/plain", None)
            .await
            .unwrap();
        s.delete_object("bkt", "k01").await.unwrap();
        s.delete_object("bkt", "k04").await.unwrap();
    })
    .await;
    // k00 twice, k02, k03, k05.
    assert_eq!((sent.named, sent.stale, sent.failed), (5, 2, 0));
    assert_eq!(sent.files, 6);
    assert_eq!(named(&r).await, 4);
    let u = r.usage();
    assert_eq!(
        (u.named.files, u.tail.files),
        (4, 2),
        "k01's, and k00's first"
    );
    assert!(r.store.pending_sends(None, 99).await.unwrap().is_empty());
    r.assert_settled().await;
}

/// An index copy made while a group is under way names none of it, and one made after, all.
#[tokio::test]
async fn an_index_copy_during_a_group_names_none_of_it() {
    let mut r = small(5).await;
    let during = Arc::new(std::sync::Mutex::new(None));
    let (dir, seen) = (r._dir.path().join("during"), during.clone());
    std::fs::create_dir(&dir).unwrap();
    meddled(&mut r, 3, |s| async move {
        let path = dir.join("ix.redb");
        s.backup_snapshot(&path).await.unwrap();
        let parts = super::super::files_send::tests::copy_parts(&path);
        *seen.lock().unwrap() = Some(parts.len());
    })
    .await;
    assert_eq!(*during.lock().unwrap(), Some(0));
    assert_eq!(named(&r).await, 5);
}

/// A delete in the middle of a group doesn't wait for the rest: what arrived is named, the upload
/// cut off is counted, and those not begun leave nothing.
#[tokio::test]
async fn a_delete_lets_go_of_a_group_at_once() {
    let mut r = small(8).await;
    let key = r.confirm_key();
    let (arrived, never) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = r.s3.state();
        s.puts_allowed = 3;
        s.hold_put = Some((arrived.clone(), never));
    }
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let inc = r.inc();
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 0,
    };
    let commits = Arc::new(AtomicU64::new(0));
    let send = async {
        let sent = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut r.state).await;
        drop(gate);
        sent.unwrap()
    };
    let delete = async {
        arrived.notified().await;
        let made = commits.clone();
        r.store.set_commit_hook(move || {
            made.fetch_add(1, SeqCst);
            true
        });
        r.gates.drain(PROJECT, Duration::from_secs(20)).await
    };
    let both = async { tokio::join!(send, delete) };
    let (sent, drained) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("the pass lets go");
    drained.unwrap();
    assert!(sent.interrupted);
    assert_eq!((sent.named, sent.tried, sent.failed), (3, 4, 0));
    let pending = r.store.pending_sends(None, 99).await.unwrap();
    assert_eq!(pending.len(), 1, "the one cut off");
    let u = r.usage();
    assert_eq!((u.named.files, u.tail.files, u.reserved.files), (3, 1, 0));
    // Recorded and abandoned together, then let go of.
    assert_eq!(commits.load(SeqCst), 2);
}

/// Unreadable and altered files among a group's: each is marked, and only the altered one that was
/// uploaded, if any, is counted. No failure of the provider's.
#[tokio::test]
async fn an_unreadable_member_is_marked_and_the_others_sent() {
    let mut r = small(6).await;
    let key = r.confirm_key();
    let bad = job(&r.store, "k02").await;
    let eio = ReadFault::Read(libc::EIO);
    r.store.set_read_fault(&bad.segments[0].id, Some(eio));
    let out = job(&r.store, "k04").await;
    let emfile = ReadFault::Read(libc::EMFILE); // the server's trouble, not the file's
    r.store.set_read_fault(&out.segments[0].id, Some(emfile));
    let sent = r.pass(&key).await;
    assert_eq!((sent.named, sent.unreadable, sent.failed), (4, 1, 1));
    assert_eq!(r.s3.state().puts, 4);
    assert!(r.store.pending_sends(None, 99).await.unwrap().is_empty());
    assert_eq!(r.usage().tail.files, 0);
    assert_eq!(left(&r).await, ["k02", "k04"]);
    r.assert_settled().await;
    r.store.set_read_fault(&out.segments[0].id, None);
    r.store.set_read_fault(&bad.segments[0].id, None);
    super::super::files_send::unreadable_tests::marked(&r, "k02", RETRY_SECS).await;
    assert_eq!(r.pass(&key).await.named, 2);
}

/// Near the limit the sum doesn't fit, so they go one by one: the oldest that do, and the refusal
/// is of the one that doesn't. If the provider takes none, three end the pass here too.
#[tokio::test]
async fn a_group_over_the_limit_goes_one_by_one() {
    let one = sealed_len(7).unwrap();
    let mut r = small(6).await;
    let key = r.confirm_key();
    allow(&r, 4, one);
    let sent = r.pass(&key).await;
    assert_eq!((sent.named, sent.refused), (4, Some(one)));
    assert_eq!(left(&r).await, ["k04", "k05"]);
    r.assert_settled().await;

    let mut r = small(6).await;
    let key = r.confirm_key();
    allow(&r, 4, one);
    r.s3.state().refuse_puts = true;
    let sent = r.pass(&key).await;
    assert_eq!((sent.tried, sent.failed, sent.refused), (3, 3, None));
}

/// Set the project's quota so that `files` of `one` bytes each may be off-host, and not one more.
fn allow(r: &Rig, files: u64, one: u64) {
    // The limit follows the plan's storage; what it leaves for backups is the store's to say.
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 1;
    let (mut lo, mut hi) = (0u64, one * 100);
    let mut limit = |bytes: u64| {
        q.storage_bytes_max = bytes;
        r.control.set_quota(PROJECT, &q).unwrap();
        r.usage().limit.bytes
    };
    while lo < hi {
        let mid = (lo + hi) / 2;
        if limit(mid) >= files * one {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    let allowed = limit(lo);
    assert!(
        (files * one..(files + 1) * one).contains(&allowed),
        "{allowed}"
    );
}

/// The shared booking, refused, leaves no trace: no refused send, no notice, no commit.
#[tokio::test]
async fn a_group_refused_records_no_refusal() {
    let r = small(1).await;
    let inc = r.inc();
    let made = count(&r, u64::MAX, usize::MAX);
    let huge = Usage {
        bytes: u64::MAX / 4,
        files: 2,
    };
    let held = Held::take_together(&r.control, inc.owner(), huge).unwrap();
    assert!(held.is_none());
    assert_eq!(made.both(), (0, 0));
}

/// A group's commit fails, that of the journal or that of the records: its files go, or are
/// recorded, one by one, and none is sent twice.
#[tokio::test]
async fn a_failed_group_commit_falls_back_to_one_by_one() {
    for fails in [0, 1] {
        let mut r = small(4).await;
        let key = r.confirm_key();
        r.pass(&key).await;
        put(&r, 4..9).await;
        let n = AtomicU64::new(0);
        r.store
            .set_commit_hook(move || n.fetch_add(1, SeqCst) != fails);
        let sent = r.pass(&key).await;
        assert_eq!((sent.named, sent.failed), (5, 0), "commit {fails}");
        assert_eq!(r.versions(), 9);
        assert!(r.store.pending_sends(None, 99).await.unwrap().is_empty());
        r.assert_settled().await;
    }
}

/// Files whose records can't be written at all fail as sends do: counted, still journalled, and
/// found at the provider by the next pass.
#[tokio::test]
async fn files_sent_but_not_recorded_are_found_again() {
    let mut r = small(1).await;
    let key = r.confirm_key();
    r.pass(&key).await;
    put(&r, 1..5).await;
    let n = AtomicU64::new(0);
    // The journal's commit goes well; the group's record, and two of the four's own, don't.
    r.store
        .set_commit_hook(move || !(1..=3).contains(&n.fetch_add(1, SeqCst)));
    let sent = r.pass(&key).await;
    assert_eq!((sent.named, sent.failed), (2, 2));
    assert_eq!(r.store.pending_sends(None, 99).await.unwrap().len(), 2);
    let u = r.usage();
    assert_eq!((u.named.files, u.tail.files, u.reserved.files), (3, 2, 0));
    let sent = r.pass(&key).await;
    assert_eq!((sent.resolved.finished, sent.named, sent.files), (2, 2, 0));
    assert_eq!(r.versions(), 5, "none sent twice");
    r.assert_settled().await;
}

/// A crash leaves a whole group in doubt and its project is deleted before anything looks: every
/// one is counted, whether it had arrived or not.
#[tokio::test]
async fn a_project_deleted_after_a_crash_counts_its_group() {
    let mut r = small(12).await;
    r.round().await;
    put(&r, 12..20).await;
    // Dead as soon as the group is journalled (named total, booking, journal).
    let made = count(&r, 3, 5);
    try_round(&mut r).await;
    assert_eq!(made.both(), (1, 2));
    let r = restart(r);
    let journalled = r.store.pending_sends(None, 99).await.unwrap();
    assert_eq!(journalled.len(), 8);
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    let now = super::super::now_unix();
    for _ in 0..2 {
        super::super::files_ledger::count_deleted(&r.control, &r.store, PROJECT, now)
            .await
            .unwrap();
    }
    r.control.reset_backup_reservations().unwrap();
    let (u, off_host) = (r.usage(), held(&r));
    assert_eq!((u.named.files, u.tail.files), (0, 20));
    assert_eq!(off_host.len(), 17);
    let ids: BTreeSet<_> = off_host.iter().map(|(name, _)| name).collect();
    assert_eq!(ids.len(), 17);
}

/// A group pays for one set of commits, and an eighth as much for each file besides the first.
#[tokio::test]
async fn a_group_pays_once_and_a_little_for_each_file() {
    assert_eq!(charge(4_000_000, 1), 4_000_000);
    assert_eq!(charge(4_000_000, 16), 11_500_000);
    assert_eq!(charge(0, 16), 0);
    let mut r = small(9).await;
    let key = r.confirm_key();
    let limit = jkbase_pace::ReadLimit::bytes_per_sec(u64::MAX);
    limited(&mut r, &limit);
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 1 << 40,
    };
    let sent = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut r.state).await;
    assert_eq!(sent.unwrap().named, 9);
    assert_eq!(limit.taken() >> 40, 2, "one, and eight eighths");
}

/// If a group's record can't be made in one commit, each of those made instead is paid for.
#[tokio::test]
async fn files_recorded_one_by_one_pay_for_it() {
    let mut r = small(0).await;
    let key = r.confirm_key();
    r.pass(&key).await;
    put(&r, 0..8).await;
    let limit = jkbase_pace::ReadLimit::bytes_per_sec(u64::MAX);
    limited(&mut r, &limit);
    // The journal's commit goes well, the group's record doesn't.
    let made = AtomicU64::new(0);
    r.store
        .set_commit_hook(move || made.fetch_add(1, SeqCst) != 1);
    let (gate, inc) = (r.gates.try_enter(PROJECT).unwrap(), r.inc());
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 8 << 40,
    };
    let sent = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut r.state).await;
    assert_eq!(sent.unwrap().named, 8);
    assert_eq!(
        limit.taken() >> 40,
        8 + 7 + 8 * 2,
        "eight commits, a quarter each"
    );
}

/// What a crash leaves of a group, one pass looks up, with room for what else is in doubt.
#[test]
fn a_group_is_well_within_what_a_pass_looks_up() {
    let look = LookUps::default();
    assert!(GROUP_FILES * 4 <= look.files);
    assert!(GROUP_BYTES * 4 <= look.bytes);
}
