//! The store as the backup job's threads use it, at the lowest priority.

use super::*;
use jkbase_pace::priority::{DropAtNormal, io_is_idle, lower_this_thread, watch};
use jkbase_pace::scratch::{Op, noted};
use std::sync::mpsc;

/// Run `f` as a lane of the job does: on a lowered thread with a runtime of its own.
fn lane<F: Future<Output = ()>>(
    f: impl FnOnce() -> F + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        lower_this_thread().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f());
        assert!(io_is_idle(), "the lane's thread");
    })
}

#[test]
fn a_lane_does_nothing_to_a_live_index_in_the_idle_class() {
    let dir = root("priority");
    let at = dir.clone();
    lane(|| async move {
        let s = ObjectStore::open(&at).unwrap();
        assert!(io_is_idle(), "after opening");
        // Its last handle may be a lane's, whose thread then writes what closing it does.
        let closes: &DropAtNormal<Index> = &s.inner.index;
        assert!(closes.layout().is_ok());
        let inner = &s.inner;
        let pool = || async { tokio::task::spawn_blocking(io_is_idle).await.unwrap() };
        assert!(pool().await, "the lane's pool");
        assert!(!inner.ix(|_| Ok(io_is_idle())).await.unwrap(), "a read");
        assert!(pool().await, "after a read");
        // On whatever thread, permit or not.
        let write = |ix: &Index| ix.write_probe(|| Ok(io_is_idle()));
        assert!(!write(&inner.index).unwrap());
        assert!(!inner.ix(write).await.unwrap());
        assert!(!inner.ixw(write).await.unwrap());
        // One thread in the pool by now, so it is the one that wrote.
        assert!(pool().await, "after it");
        let failed = |ix: &Index| ix.write_probe(|| -> Result<()> { panic!("in the write") });
        assert!(inner.ixw(failed).await.is_err());
        assert!(pool().await, "a panic");
        assert!(!inner.ixw(write).await.unwrap(), "the permit came back");
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The permit isn't handed to a lane that has yet to be run to use it.
#[test]
fn a_lane_that_isnt_run_keeps_nobody_from_writing() {
    let dir = root("priority-permit");
    let s = ObjectStore::open(&dir).unwrap();
    let held = s.inner.write_permit.try_acquire().unwrap();
    let ((queued, is_queued), (run, runs)) = (mpsc::channel(), mpsc::channel::<()>());
    let theirs = ObjectStore::open(&dir).unwrap(); // the same store
    let stuck = lane(|| async move {
        let mut write = Box::pin(theirs.create_bucket("lane"));
        assert!(futures_util::poll!(&mut write).is_pending());
        queued.send(()).unwrap();
        runs.recv().unwrap(); // its runtime polls nothing meanwhile
        write.await.unwrap();
    });
    is_queued.recv().unwrap();
    std::thread::sleep(Duration::from_millis(100)); // let it queue first
    drop(held);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let done = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), s.create_bucket("tenant")).await
    });
    run.send(()).unwrap();
    stuck.join().unwrap();
    done.expect("held up by the lane").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// As for any other caller: what goes away while it queues writes nothing.
#[test]
fn a_lanes_write_given_up_while_queued_is_not_made() {
    let dir = root("priority-given-up");
    let s = ObjectStore::open(&dir).unwrap();
    lane(|| async move {
        let held = s.inner.write_permit.acquire().await.unwrap();
        let write = s.create_bucket("given-up");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), write)
                .await
                .is_err()
        );
        drop(held);
        s.create_bucket("next").await.unwrap();
        // It may queue behind that one.
        let _all = s.inner.write_permit.acquire().await.unwrap();
        assert_eq!(s.list_buckets().await.unwrap(), ["next"]);
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Whoever waits for a lock a lane waits for too gets it no later for that.
#[test]
fn a_lane_waits_for_a_lock_at_normal_priority() {
    let dir = root("priority-locks");
    let s = ObjectStore::open(&dir).unwrap();
    let ((held, until_dropped), (begun, is_begun)) = (mpsc::channel::<()>(), mpsc::channel());
    let writes = ObjectStore::open(&dir).unwrap(); // the same store
    let writer = std::thread::spawn(move || {
        let write = || {
            begun.send(()).unwrap();
            Ok(until_dropped.recv().unwrap_err())
        };
        writes.inner.index.write_probe(write).unwrap();
    });
    is_begun.recv().unwrap();
    let theirs = ObjectStore::open(&dir).unwrap(); // the same store
    assert!(
        watch::waits_at_normal(held, move || {
            theirs.inner.index.write_probe(|| Ok(())).unwrap();
        }),
        "the index's writer lock"
    );
    writer.join().unwrap();
    let slot = OPEN.lock().unwrap()[&dir].clone();
    let at = dir.clone();
    assert!(
        watch::waits_at_normal(slot.lock().unwrap(), move || {
            ObjectStore::open(&at).unwrap();
        }),
        "the root's slot"
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Both kinds of snapshot, and what is made of one: no part of it in the idle class, whether it
/// works out or not.
#[test]
fn a_lanes_scratch_copies_are_made_and_removed_at_normal_priority() {
    let dir = root("priority-scratch");
    let at = dir.clone();
    lane(|| async move {
        let s = ObjectStore::open(&at).unwrap();
        s.create_bucket("bkt").await.unwrap();
        let ix = &s.inner.index;
        noted();
        let seen = |what: &str| {
            let ops = noted();
            assert!(ops.iter().all(|(_, idle)| !idle), "{what}: {ops:?}");
            let had = |op| ops.iter().any(|(o, _)| *o == op);
            assert!(had(Op::Create) && had(Op::Write), "{what}: {ops:?}");
            (had(Op::Link), had(Op::Remove))
        };
        ix.snapshot_to(&at.join("whole")).unwrap();
        assert_eq!(seen("a snapshot"), (true, true));
        ix.snapshot_to(&at.join("whole")).unwrap_err();
        noted();
        let copy = at.join("copy");
        ix.backup_snapshot(&copy).unwrap();
        assert_eq!(seen("a backup's"), (true, true));
        let copy = crate::BackupCopyReader::open_scratch(&copy).unwrap();
        let none = std::collections::HashSet::new();
        copy.order_by_file(&at.join("order"), &none, &jkbase_pace::ReadLimit::none())
            .unwrap();
        seen("by file");
        crate::BackupCopyReader::open_scratch(&at.join("none"))
            .err()
            .expect("there is none");
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `sync_dir_blocking` refuses the idle class.
#[test]
fn a_lane_deletes_a_segment_at_normal_priority() {
    let dir = root("priority-delete");
    let at = dir.clone();
    lane(|| async move {
        use crate::segments::SegmentStore;
        let s = LocalSegments::open(&at).unwrap();
        let id = "00".repeat(16);
        let path = crate::segments::local_path(&at, &id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"x").unwrap();
        s.delete(&id).await.unwrap();
        assert!(!path.exists());
        s.delete(&id).await.unwrap();
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each step of a group is a commit of the lane's own.
#[test]
fn a_lanes_group_is_written_at_normal_priority() {
    use super::backup_group::{objects, sent_of, upload_of};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (dir, s) = rt.block_on(objects("priority-group", &["a", "b"]));
    lane(|| async move {
        let jobs = super::backup::queued(&s).await;
        let idle = Arc::new(std::sync::Mutex::new(Vec::new()));
        let commits = idle.clone();
        s.set_commit_hook(move || {
            commits.lock().unwrap().push(io_is_idle());
            true
        });
        let noted = || std::mem::take(&mut *idle.lock().unwrap());
        let files = jobs.iter().map(upload_of).collect();
        s.begin_group_send(files).await.unwrap();
        assert_eq!(noted(), [false], "begun");
        let sent = jobs.iter().map(|j| sent_of(j, b"payload")).collect();
        s.finish_group_send(sent, Vec::new()).await.unwrap();
        assert_eq!(noted(), [false], "finished");
        s.release_jobs(&jobs).await.unwrap();
        assert_eq!(noted(), [false], "released");
        let pool = tokio::task::spawn_blocking(io_is_idle).await.unwrap();
        assert!(pool, "the lane's pool, after them");
        let _ = std::fs::remove_dir_all(&dir);
    })
    .join()
    .unwrap();
}
