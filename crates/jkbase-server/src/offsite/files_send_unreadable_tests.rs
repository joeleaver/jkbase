//! Files this server can't read from its own disk, beside ones it can: the rig is
//! `files_send_tests`'.

use super::tests::{PROJECT, Rig, TENANT, rig};
use super::*;
use crate::offsite::files_ledger::tests::three_segments;
use crate::offsite::send_version::{MAX_RETRIES, RETRY_SECS, unread};
use jkbase_control::api::{FilesBackup, ObjectStoreHooks};
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::StorageClass::Standard;
use jkbase_objectstore::{ObjectError, ReadFault};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;

/// What became of a segment's file.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Damage {
    Lost,
    /// Shorter than the index says.
    Cut,
    /// Opens, and fails when read, as one on bad sectors does: a directory in its place.
    Unread,
}
use Damage::{Cut, Lost, Unread};

pub(super) fn segment_file(r: &Rig, id: &str, segment: &str) -> PathBuf {
    fn find(dir: &Path, name: &str) -> Option<PathBuf> {
        std::fs::read_dir(dir).unwrap().find_map(|e| {
            let path = e.unwrap().path();
            match path.ends_with(name) {
                true => Some(path),
                false => path.is_dir().then(|| find(&path, name))?,
            }
        })
    }
    find(&r.data_dir().join("objectstore").join(id), segment).unwrap()
}

pub(in crate::offsite) async fn job(store: &ObjectStore, key: &str) -> BackupJob {
    let jobs = store.next_backup_batch(1_000).await.unwrap();
    jobs.into_iter().find(|j| j.key == key).unwrap()
}

/// Damage the last segment of the rig's project's file `key`. Returns its file.
pub(crate) async fn damage(r: &Rig, key: &str, how: Damage) -> PathBuf {
    let job = job(&r.store, key).await;
    let path = segment_file(r, PROJECT, &job.segments.last().unwrap().id);
    match how {
        Cut => drop(std::fs::File::create(&path).unwrap()),
        Lost => std::fs::remove_file(&path).unwrap(),
        Unread => {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
    }
    path
}

/// Make reads of the rig's project's file `key`'s last segment fail.
async fn fault(r: &Rig, key: &str, how: Option<ReadFault>) {
    let job = job(&r.store, key).await;
    r.store
        .set_read_fault(&job.segments.last().unwrap().id, how);
}

pub(in crate::offsite) async fn left(r: &Rig) -> Vec<String> {
    let jobs = r.store.next_backup_batch(1_000).await.unwrap();
    jobs.into_iter().map(|j| j.key).collect()
}

async fn put(r: &Rig, keys: &[&str]) {
    for k in keys {
        r.put(k, b"alpha", Standard).await;
    }
}

/// Say that the file `key` was found unreadable `secs` ago.
pub(in crate::offsite) async fn marked(r: &Rig, key: &str, secs: u64) {
    let job = job(&r.store, key).await;
    let at = Some(now_unix() - secs);
    assert!(r.store.note_unreadable(&job, at).await.unwrap());
}

/// The three oldest can't be read, each in its own way: the later ones are sent all the same,
/// and nothing of the three is, nor is anything left pending or booked.
#[tokio::test]
async fn unreadable_files_stop_no_later_one() {
    for how in [
        [Cut, Cut, Cut],
        [Unread, Unread, Unread],
        [Lost, Cut, Unread],
    ] {
        let mut r = rig().await;
        r.confirm_key();
        put(&r, &["a", "b", "c", "good", "last"]).await;
        for (k, how) in ["a", "b", "c"].into_iter().zip(how) {
            damage(&r, k, how).await;
        }
        for _ in 0..3 {
            r.round().await;
            assert_eq!(left(&r).await, ["a", "b", "c"], "{how:?}");
            assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 3);
            assert_eq!(r.versions(), 2);
            r.assert_settled().await;
        }
    }
}

/// A provider that fails still ends the pass at its third failure, however many unreadable files
/// lie between; those cost it no request.
#[tokio::test]
async fn a_failing_provider_still_ends_a_pass_among_unreadable_files() {
    let mut r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a", "g1", "b", "g2", "c", "g3", "d", "g4", "g5"]).await;
    for k in ["a", "b", "c", "d"] {
        damage(&r, k, Cut).await;
    }
    r.s3.state().refuse_puts = true;
    let pass = r.pass(&key).await;
    assert_eq!((pass.failed, pass.unreadable, pass.stale), (3, 3, 0));
    assert_eq!(r.s3.state().puts, 3);
    assert_eq!(pass.held_up(), Some(WaitingWhy::SendingFailing));
    r.s3.state().refuse_puts = false;
    let pass = r.pass(&key).await;
    assert_eq!((pass.named, pass.failed, pass.unreadable), (5, 0, 1));
    assert_eq!(pass.held_up(), None);
    assert_eq!(left(&r).await, ["a", "b", "c", "d"]);
}

/// More unreadable files than a turn tries: each turn finds some and starts past those the last
/// one did, a restart between or not, so the good one behind them all is reached. Then they
/// cost a pass nothing.
#[tokio::test]
async fn a_good_file_behind_many_unreadable_ones_is_reached() {
    let few = SendLimits {
        versions: 5,
        round: Duration::ZERO,
        ..SendLimits::default()
    };
    let mut r = rig().await;
    let key = r.confirm_key();
    for i in 0..23 {
        let k = format!("k{i:02}");
        put(&r, &[&k]).await;
        damage(&r, &k, Lost).await;
    }
    put(&r, &["good"]).await;
    for turn in 1..=5 {
        assert_eq!(left(&r).await.len(), 24, "turn {turn}");
        r.round_with(few).await;
        r.state = FilesState::default(); // a restart
    }
    assert_eq!(left(&r).await.len(), 23);
    assert_eq!(r.pass(&key).await.tried, 0, "none is due yet");

    // In one round too: passes cut short among them go on.
    let mut r = rig().await;
    r.confirm_key();
    for i in 0..12 {
        let k = format!("k{i:02}");
        put(&r, &[&k]).await;
        damage(&r, &k, Unread).await;
    }
    put(&r, &["good"]).await;
    let round = r
        .round_with(SendLimits {
            versions: 5,
            ..SendLimits::default()
        })
        .await;
    assert_eq!((round.passes, left(&r).await.len()), (3, 12));
}

/// One project's unreadable files take turns from neither its owner's others nor anybody
/// else's.
#[tokio::test]
async fn unreadable_files_cost_no_other_project_its_turn() {
    let mut r = rig().await;
    r.confirm_key();
    put(&r, &["a", "b", "c", "good"]).await;
    for k in ["a", "b", "c"] {
        damage(&r, k, Cut).await;
    }
    let mut others = Vec::new();
    for (id, tenant) in [("own", TENANT), ("other", "another")] {
        let store = r.project(id, tenant).await;
        store
            .put_object_with("bkt", "k", &b"x"[..], Default::default())
            .await
            .unwrap();
        drop(store);
        let generation = r.control.project_generation(id).unwrap().unwrap();
        r.control
            .ensure_project_data_key(id, &generation, &r.keys.host_key, &r.keys.recovery)
            .unwrap();
        others.push(id);
    }
    let pending = r.control.pending_project_data_keys().unwrap();
    r.control.confirm_project_data_keys(&pending).unwrap();
    r.round().await;
    assert_eq!(left(&r).await, ["a", "b", "c"]);
    for id in others {
        let store = r.svc.pass_store(id).await.unwrap().unwrap();
        assert_eq!(store.waiting_files().await.unwrap().files, 0, "{id}");
        r.svc.close_store(store).await;
    }
}

/// An unreadable file is tried again an hour later, not before; repaired it is sent, and
/// uploaded again it is at once.
#[tokio::test]
async fn an_unreadable_file_is_sent_once_repaired_or_replaced() {
    let mut r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a", "b"]).await;
    let file = damage(&r, "a", Cut).await;
    damage(&r, "b", Lost).await;
    assert_eq!(r.pass(&key).await.unreadable, 2);
    std::fs::write(&file, b"alpha").unwrap();
    marked(&r, "a", RETRY_SECS - 60).await;
    assert_eq!(r.pass(&key).await.tried, 0);
    marked(&r, "a", RETRY_SECS).await;
    let pass = r.pass(&key).await;
    assert_eq!((pass.named, pass.unreadable), (1, 0));
    assert_eq!(left(&r).await, ["b"]);
    put(&r, &["b"]).await;
    assert_eq!(r.pass(&key).await.named, 1);
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 0);
    r.assert_settled().await;
}

/// A pass tries no more than so many again in vain, those longest untried first, so every one
/// gets its try; the good file behind them waits for none of it.
#[tokio::test]
async fn retries_go_round_and_are_bounded() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let mut last = PathBuf::new();
    for i in 0..MAX_RETRIES + 3 {
        let k = format!("k{i:02}");
        put(&r, &[&k]).await;
        last = damage(&r, &k, Cut).await;
        // One stamped by a clock that was ahead is as good as due.
        match i {
            0 => {
                let ahead = Some(now_unix() + 9 * RETRY_SECS);
                let job = job(&r.store, &k).await;
                r.store.note_unreadable(&job, ahead).await.unwrap();
            }
            _ => marked(&r, &k, 2 * RETRY_SECS).await,
        }
    }
    put(&r, &["good"]).await;
    std::fs::write(&last, b"alpha").unwrap();
    let pass = r.pass(&key).await;
    assert_eq!((pass.unreadable, pass.named), (MAX_RETRIES as u64, 1));
    let pass = r.pass(&key).await;
    assert_eq!((pass.unreadable, pass.named), (2, 1), "the repaired one");
    assert_eq!(r.pass(&key).await.tried, 0);
}

/// Time spent on retries in vain is bounded as well.
#[tokio::test]
async fn retries_end_with_their_time() {
    let r = rig().await;
    put(&r, &["a"]).await;
    // One reading of the clock: the stamp and the time asked about are the same second.
    let now = now_unix();
    let long_ago = now - 2 * RETRY_SECS;
    let job = job(&r.store, "a").await;
    let noted = r.store.note_unreadable(&job, Some(long_ago)).await;
    assert!(noted.unwrap());
    let time = Duration::from_secs(2);
    let mut retries = Retries::due(&r.store, now, time).await.unwrap();
    retries.failed(time / 2);
    assert!(retries.more() && !retries.held()(long_ago));
    retries.failed(time / 2);
    assert!(!retries.more() && retries.held()(long_ago));
}

fn quota(r: &Rig, bytes: u64) {
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = bytes;
    r.control.set_quota(PROJECT, &q).unwrap();
}

/// At the limit an unreadable file takes no blame for it and holds up none that fits, try after
/// try, even one that opens at its size and only fails when read.
#[tokio::test]
async fn an_unreadable_file_does_not_stand_at_the_limit() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("big", &[7; 100_000], Standard).await;
    let file = damage(&r, "big", Lost).await;
    quota(&r, 10_000); // twice that may be sent
    for i in 0..3 {
        put(&r, &[&format!("small{i}")]).await;
        let pass = r.pass(&key).await;
        assert_eq!((pass.unreadable, pass.named, pass.refused), (1, 1, None));
        assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 1);
        std::fs::write(&file, [7; 100_000]).unwrap();
        fault(&r, "big", Some(ReadFault::Read(libc::EIO))).await;
        marked(&r, "big", RETRY_SECS).await;
    }
}

/// The rig with a file repaired that doesn't fit the limit, due another try.
async fn repaired_at_the_limit() -> Rig {
    let mut r = rig().await;
    r.confirm_key();
    r.svc.backups_on();
    r.put("big", &[7; 100_000], Standard).await;
    let file = damage(&r, "big", Lost).await;
    quota(&r, 10_000);
    r.round().await;
    assert_eq!(said(&r).await.files.why, Some(WaitingWhy::Unreadable));
    std::fs::write(&file, [7; 100_000]).unwrap();
    marked(&r, "big", RETRY_SECS).await;
    r
}

async fn said(r: &Rig) -> FilesBackup {
    r.svc.backup_files(PROJECT).await.unwrap().unwrap()
}

/// Repaired, a file that doesn't fit the limit is one like any other: the oldest, so it stops
/// the younger ones that would take the room it waits for.
#[tokio::test]
async fn a_repaired_file_waits_for_the_limit_in_its_old_place() {
    let mut r = repaired_at_the_limit().await;
    for i in 0..3 {
        put(&r, &[&format!("small{i}")]).await;
        r.round().await;
        assert_eq!(left(&r).await.len(), 2 + i, "none goes before it");
    }
    quota(&r, 1_000_000);
    r.round().await;
    assert!(left(&r).await.is_empty());
    r.assert_settled().await;
}

/// It is said to wait for the limit, to its owner and the operator, not for a disk.
#[tokio::test]
async fn a_repaired_file_is_said_to_wait_for_the_limit() {
    let mut r = repaired_at_the_limit().await;
    for _ in 0..2 {
        r.round().await;
        let said = said(&r).await;
        assert_eq!(said.files.why, Some(WaitingWhy::LimitReached));
        assert_eq!(said.files.unreadable_files, 0);
        assert!(said.refused_bytes.is_some());
        let told = r.store.overdue_files(|_| false, 9).await.unwrap();
        assert_eq!(told.unreadable, 0);
    }
}

/// A file found unreadable is sent again only as it was stored: other bytes in its place, as a
/// disk's repair may leave, are not its.
#[tokio::test]
async fn a_file_repaired_with_other_bytes_stays_unreadable() {
    let mut r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a"]).await;
    let file = damage(&r, "a", Cut).await;
    assert_eq!(r.pass(&key).await.unreadable, 1);
    for (body, named) in [(b"\0\0\0\0\0", 0), (b"alpha", 1)] {
        std::fs::write(&file, body).unwrap();
        marked(&r, "a", RETRY_SECS).await;
        let pass = r.pass(&key).await;
        assert_eq!((pass.named, pass.unreadable), (named, 1 - named));
        assert_eq!(pass.altered, 1 - named);
    }
}

/// A file that reads well after all, while the provider fails, is no longer called unreadable.
#[tokio::test]
async fn a_file_the_provider_refuses_is_not_unreadable() {
    let mut r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a"]).await;
    marked(&r, "a", RETRY_SECS).await;
    r.s3.state().refuse_puts = true;
    let pass = r.pass(&key).await;
    assert_eq!((pass.failed, pass.unreadable), (1, 0));
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 0);
    r.s3.state().refuse_puts = false;
    assert_eq!(r.pass(&key).await.named, 1);
}

/// Of a version whose last segment is lost nothing is uploaded. Where that shows only as it is
/// read, the ones before it are, once: they count, a retry doesn't repeat them, and they go to
/// the outbox when the file is replaced.
#[tokio::test]
async fn a_version_with_one_unreadable_segment_uploads_the_others_once_at_most() {
    let mut r = rig().await;
    let key = r.confirm_key();
    three_segments(&r).await;
    let name = left(&r).await.remove(0);
    fault(&r, &name, Some(ReadFault::Open(libc::EIO))).await;
    assert_eq!(r.pass(&key).await.unreadable, 1);
    assert_eq!((r.versions(), r.usage().tail.files), (0, 0));

    let unmarked = job(&r.store, &name).await;
    r.store.note_unreadable(&unmarked, None).await.unwrap();
    fault(&r, &name, Some(ReadFault::Read(libc::EIO))).await;
    for _ in 0..3 {
        assert_eq!(r.pass(&key).await.unreadable, 1);
        assert_eq!(r.versions(), 2);
        assert_eq!(r.usage().tail.files, 2, "the same two");
        assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 1);
        let kept: usize = r.state.loose.values().map(Vec::len).sum();
        assert_eq!(kept, 1, "to be released once, however often it is tried");
        r.assert_settled().await;
        marked(&r, &name, RETRY_SECS).await;
    }
    let old = job(&r.store, &name).await;
    assert_eq!(old.uploaded.len(), 2);
    put(&r, &[&name]).await;
    assert_eq!(r.pass(&key).await.named, 1);
    let kept = r.store.job_uploads(&old, now_unix()).await.unwrap();
    assert!(kept.is_empty(), "released");
    r.assert_settled().await;
}

/// A server short of handles or memory finds no file unreadable: any next one would fail too.
#[test]
fn a_server_out_of_handles_blames_no_file() {
    let seg = jkbase_objectstore::SegRef::local("s", 1);
    let unread = |e| unread(&seg, ObjectError::Io(e));
    for errno in [libc::EMFILE, libc::ENFILE, libc::ENOMEM] {
        assert!(unread(std::io::Error::from_raw_os_error(errno)).is_err());
    }
    for errno in [libc::EIO, libc::EACCES, libc::ENOENT, libc::EUCLEAN] {
        assert!(unread(std::io::Error::from_raw_os_error(errno)).is_ok());
    }
    assert!(unread(std::io::Error::other("shorter than known")).is_ok());
}

/// Nor does a pass meanwhile: it ends at the third such failure, with no file marked, and one
/// marked before stays so, as nothing of it was read.
#[tokio::test]
async fn a_pass_out_of_handles_marks_and_clears_nothing() {
    for how in [ReadFault::Open(libc::EMFILE), ReadFault::Read(libc::ENOMEM)] {
        let mut r = rig().await;
        let key = r.confirm_key();
        put(&r, &["a", "b", "c", "d"]).await;
        marked(&r, "a", RETRY_SECS).await;
        for k in ["a", "b", "c", "d"] {
            fault(&r, k, Some(how.clone())).await;
        }
        for _ in 0..2 {
            let pass = r.pass(&key).await;
            assert_eq!((pass.failed, pass.unreadable), (3, 0), "{how:?}");
            let jobs = r.store.next_backup_batch(9).await.unwrap();
            let marks: Vec<_> = jobs.iter().map(|j| j.unreadable_unix.is_some()).collect();
            assert_eq!(marks, [true, false, false, false], "{how:?}");
        }
        for k in ["a", "b", "c", "d"] {
            fault(&r, k, None).await;
        }
        assert_eq!(r.pass(&key).await.named, 4);
        r.assert_settled().await;
    }
}

/// After an outage every file that reads well again goes in one pass, as far as its limits let
/// it, though some still don't.
#[tokio::test]
async fn files_readable_again_go_in_one_pass() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let all = 2 * MAX_RETRIES + 20;
    for i in 0..all {
        let k = format!("k{i:03}");
        put(&r, &[&k]).await;
        // The first in the queue are the last tried.
        marked(&r, &k, 2 * RETRY_SECS + i as u64).await;
        if i % 20 == 0 {
            damage(&r, &k, Lost).await;
        }
    }
    let bad = all.div_ceil(20) as u64;
    let pass = r.pass(&key).await;
    assert_eq!((pass.named, pass.unreadable), (all as u64 - bad, bad));
    assert_eq!(pass.tried, all as u64, "each once");
}

/// A pass in which reading file `key` takes `by`, then fails so or goes well.
async fn pass_reading_long(
    r: &mut Rig,
    data_key: &DataKey,
    key: &str,
    then: Option<i32>,
    by: Duration,
) -> SendReport {
    let (held, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let how = ReadFault::Hold(held.clone(), go_on.clone(), then);
    fault(r, key, Some(how)).await;
    tokio::time::pause();
    let late = async {
        held.notified().await;
        tokio::time::advance(by).await;
        loop {
            go_on.notify_one(); // an upload after it reads at once
            held.notified().await;
        }
    };
    // A stopped clock jumps to the next timer whenever every task waits: this one never does.
    let awake = async {
        loop {
            tokio::task::yield_now().await;
        }
    };
    let pass = tokio::select! {
        p = r.pass(data_key) => p,
        () = late => unreachable!(),
        () = awake => unreachable!(),
    };
    tokio::time::resume();
    pass
}

/// A read again longer than a whole turn: in vain, another file goes all the same, and only one;
/// if it went well the turn is over, and the file goes first in the next.
#[tokio::test]
async fn a_long_read_again_neither_starves_others_nor_is_lost() {
    let by = SendLimits::default().wall * 2;
    let mut r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a", "b", "c"]).await;
    marked(&r, "a", RETRY_SECS).await;
    let pass = pass_reading_long(&mut r, &key, "a", Some(libc::EIO), by).await;
    assert_eq!((pass.unreadable, pass.named, pass.cut), (1, 1, true));
    assert_eq!(left(&r).await, ["a", "c"]);

    marked(&r, "a", RETRY_SECS).await;
    let pass = pass_reading_long(&mut r, &key, "a", None, by).await;
    assert_eq!((pass.unreadable, pass.named, pass.cut), (0, 0, true));
    assert!(!pass.stalled());
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 0);
    fault(&r, "a", None).await;
    quota(&r, 1); // room for no more than it
    assert_eq!(r.pass(&key).await.tried, 1);
}

/// Overwritten while it is read again, a file that wouldn't fit the limit refuses no pass: what
/// replaced it does fit, and goes in this one.
#[tokio::test]
async fn a_file_replaced_during_its_read_again_does_not_stand_at_the_limit() {
    let mut r = repaired_at_the_limit().await;
    let key = r.confirm_key();
    let (held, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let hold = ReadFault::Hold(held.clone(), go_on.clone(), None);
    fault(&r, "big", Some(hold)).await;
    let store = r.store.clone();
    let overwrite = async {
        held.notified().await;
        store
            .put_object("bkt", "big", &b"small"[..], "text/plain", None)
            .await
            .unwrap();
        go_on.notify_one();
    };
    let (pass, ()) = tokio::join!(r.pass(&key), overwrite);
    assert_eq!((pass.stale, pass.named, pass.refused), (1, 1, None));
    assert_eq!((pass.unreadable, pass.failed), (0, 0));
    assert!(left(&r).await.is_empty());
    r.assert_settled().await;
}

/// A delete waits for no read again.
#[tokio::test]
async fn a_delete_cuts_a_read_again() {
    let r = rig().await;
    let key = r.confirm_key();
    put(&r, &["a"]).await;
    marked(&r, "a", RETRY_SECS).await;
    let (held, never) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    fault(&r, "a", Some(ReadFault::Hold(held.clone(), never, None))).await;
    let gate = r.gates.try_enter(PROJECT).unwrap();
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits: SendLimits::default(),
        file_charge: 0,
    };
    let (inc, mut state) = (r.inc(), FilesState::default());
    let send = async {
        let report = send_project(ctx, &r.svc, &r.store, &inc, &key, &gate, &mut state).await;
        drop(gate);
        report.unwrap()
    };
    let delete = async {
        held.notified().await;
        r.gates.drain(PROJECT, Duration::from_secs(20)).await
    };
    let both = async { tokio::join!(send, delete) };
    let (report, _drained) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("the pass lets go");
    assert!(report.interrupted);
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 1);
}
