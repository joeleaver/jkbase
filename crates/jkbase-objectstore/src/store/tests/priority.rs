//! The store as the backup job's threads use it, at the lowest priority.

use super::*;
use jkbase_pace::priority::{io_is_idle, lower_this_thread};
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
fn a_lanes_writes_are_not_idle_and_its_reads_are() {
    let dir = root("priority");
    let at = dir.clone();
    lane(|| async move {
        let s = ObjectStore::open(&at).unwrap();
        assert!(io_is_idle(), "after opening");
        let inner = &s.inner;
        assert!(inner.ix(|_| Ok(io_is_idle())).await.unwrap(), "a read");
        // On whatever thread, permit or not.
        let write = |ix: &Index| ix.write_probe(|| Ok(io_is_idle()));
        assert!(!write(&inner.index).unwrap());
        assert!(!inner.ix(write).await.unwrap());
        assert!(!inner.ixw(write).await.unwrap());
        // One thread in the pool by now, so it is the one that wrote.
        assert!(inner.ix(|_| Ok(io_is_idle())).await.unwrap(), "after it");
        let failed = |ix: &Index| ix.write_probe(|| -> Result<()> { panic!("in the write") });
        assert!(inner.ixw(failed).await.is_err());
        assert!(inner.ix(|_| Ok(io_is_idle())).await.unwrap(), "a panic");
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
