//! Reading under the read limits: the bytes are right on both paths, one project's disk budget
//! slows only that project, and what the disk reads is what is charged, wherever it is read.
//! The charging tests need the test directory on a real disk (not tmpfs), as CI's is: each
//! evicts its file, so a read of it is from disk, and would fail if that read went unpaid.

use super::Hosting;
use crate::edge::disk::{Charge, Disk, TenantFile};
use crate::edge::read::{CHUNK, SLOW_CHUNK, read_chunk, read_from_disk, try_cached};
use crate::edge::{EdgeConfig, EdgeInner, EdgeMode, ReadLimitsConfig, StaticEdge};
use jkbase_common::served_deployment::ServedDeployments;
use std::fs::File;
use std::future::Future;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

fn edge(h: &Hosting, limits: ReadLimitsConfig) -> Arc<EdgeInner> {
    let config = EdgeConfig {
        hosting_dir: h.dir.clone(),
        mode: EdgeMode::Serve,
        serve_projects: Default::default(),
        switch: Default::default(),
        sample_one_in: 0,
        max_compares: 1,
        limits,
    };
    StaticEdge::new(config, ServedDeployments::default())
        .unwrap()
        .inner
}

/// A budget of `bps` bytes a second and no operations limit.
fn bytes_only(bps: u64) -> ReadLimitsConfig {
    ReadLimitsConfig {
        project_read_bps: bps,
        project_read_iops: 0,
        ..ReadLimitsConfig::default()
    }
}

/// A file of `len` patterned bytes, written to disk, opened `POSIX_FADV_RANDOM` as the edge
/// opens tenant files (`beneath.rs`), so a read from disk reads just what it asked for.
fn file(h: &Hosting, name: &str, len: usize) -> (Arc<TenantFile>, Vec<u8>, File) {
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let path = h.dir.join(name);
    std::fs::write(&path, &bytes).unwrap();
    let f = File::open(path).unwrap();
    f.sync_all().unwrap();
    // SAFETY: plain syscall on an open descriptor.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
    let raw = f.try_clone().unwrap();
    warm(&raw);
    (Arc::new(TenantFile::new(f)), bytes, raw)
}

/// Read all of `f` unmetered, so its pages are in the page cache: a freshly written file's may
/// already have been reclaimed when the machine is busy.
fn warm(f: &File) {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while let Ok(n) = f.read_at(&mut buf, off) {
        if n == 0 {
            break;
        }
        off += n as u64;
    }
}

/// Drop `f`'s pages from the page cache (written back by `file`), so its next read is from disk.
fn evict(f: &File) {
    // SAFETY: plain syscall on an open descriptor.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

/// A job reading the whole of `f` (in 1 MiB reads), returning how much it read.
fn read_all(f: Arc<TenantFile>) -> impl FnOnce(&Disk) -> u64 + Send + 'static {
    move |d| {
        let mut buf = vec![0u8; 1 << 20];
        let mut off = 0u64;
        while let Ok(n) = f.read_at(d, &mut buf, off) {
            if n == 0 {
                break;
            }
            off += n as u64;
        }
        off
    }
}

#[tokio::test]
async fn both_paths_read_the_right_bytes() {
    let h = Hosting::new("read-bytes");
    let edge = edge(&h, ReadLimitsConfig::default());
    let (f, bytes, _) = file(&h, "f", SLOW_CHUNK + 1000);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");

    // Just written, so cached: the fast path answers, at most a chunk of it.
    let hit = try_cached(&project, &f, 10, 100)
        .unwrap()
        .expect("a freshly written file is cached");
    assert_eq!(&hit[..], &bytes[10..110]);
    let hit = try_cached(&project, &f, 0, usize::MAX).unwrap().unwrap();
    assert_eq!(&hit[..], &bytes[..CHUNK]);

    // The pool path reads at most a slow chunk, from the offset.
    let disk = |off: u64, want: usize| {
        read_from_disk(
            edge.clone(),
            pid.clone(),
            project.clone(),
            f.clone(),
            off,
            want,
        )
    };
    assert_eq!(
        &disk(5, usize::MAX).await.unwrap()[..],
        &bytes[5..5 + SLOW_CHUNK]
    );
    // Short at the end of the file, and an error past it (the file shrank under a promise).
    let tail = disk(SLOW_CHUNK as u64, 4096).await.unwrap();
    assert_eq!(&tail[..], &bytes[SLOW_CHUNK..]);
    let end = bytes.len() as u64;
    assert!(disk(end, 10).await.is_err());
    // The file's last page is cached, so the fast path reads there too and finds the end.
    assert!(try_cached(&project, &f, end, 10).is_err());
    // Past that page nothing is cached: the fast path leaves it to the pool, which fails it.
    let beyond = end + 2 * 4096;
    assert!(try_cached(&project, &f, beyond, 10).unwrap().is_none());
    assert!(
        read_chunk(&edge, &pid, &project, &f, beyond, 10)
            .await
            .is_err()
    );
    assert!(
        read_chunk(&edge, &pid, &project, &f, end, 10)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn one_projects_budget_slows_only_that_project() {
    let h = Hosting::new("read-budget");
    // One slow chunk a second: the first is the bucket's burst, the third waits a second.
    let edge = edge(&h, bytes_only(SLOW_CHUNK as u64));
    let (f, _, raw) = file(&h, "f", 4 * SLOW_CHUNK);
    let raw = Arc::new(raw);
    let read = |p: &'static str, off: u64| {
        let (edge, f, raw) = (edge.clone(), f.clone(), raw.clone());
        async move {
            let project = edge.limits.project(p);
            evict(&raw);
            let started = Instant::now();
            read_from_disk(edge, Arc::from(p), project, f, off, SLOW_CHUNK)
                .await
                .unwrap();
            started.elapsed()
        }
    };
    assert!(
        read("hog", 0).await < Duration::from_millis(500),
        "the burst is free"
    );
    // Out of budget but not in debt: this read runs at once and puts the hog a second in debt.
    assert!(read("hog", SLOW_CHUNK as u64).await < Duration::from_millis(500));
    let (hog, other) = tokio::join!(read("hog", 2 * SLOW_CHUNK as u64), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        read("quiet", 0).await
    });
    assert!(
        hog >= Duration::from_millis(800),
        "over budget, the hog waits: {hog:?}"
    );
    assert!(
        other < Duration::from_millis(500),
        "nobody else does: {other:?}"
    );
}

#[tokio::test]
async fn a_reader_that_gives_up_while_waiting_costs_nothing() {
    let h = Hosting::new("read-cancel");
    let edge = edge(&h, bytes_only(SLOW_CHUNK as u64));
    let (f, _, raw) = file(&h, "f", 2 * SLOW_CHUNK);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");
    let read = || {
        read_from_disk(
            edge.clone(),
            pid.clone(),
            project.clone(),
            f.clone(),
            0,
            SLOW_CHUNK,
        )
    };
    // The burst, then one chunk into debt: a second's wait.
    evict(&raw);
    read().await.unwrap();
    evict(&raw);
    read().await.unwrap();
    let owed = project.debt_wait();
    assert!(owed > Duration::from_millis(500), "{owed:?}");
    // Visitors who give up while waiting (a disconnect, compare's deadline) add nothing.
    for _ in 0..50 {
        assert!(
            tokio::time::timeout(Duration::from_millis(2), read())
                .await
                .is_err()
        );
    }
    let after = project.debt_wait();
    assert!(
        after <= owed,
        "50 abandoned reads ran up debt: {owed:?} -> {after:?}"
    );
}

#[tokio::test]
async fn a_reader_that_gives_up_once_queued_still_pays() {
    let h = Hosting::new("read-gone");
    // One pool thread, so the read is surely still queued when its visitor goes.
    let edge = edge(
        &h,
        ReadLimitsConfig {
            threads: 1,
            ..bytes_only(1024)
        },
    );
    let (f, _, raw) = file(&h, "f", SLOW_CHUNK);
    let project = edge.limits.project("p");
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let busy = edge.limits.project("busy");
    let blocker = tokio::spawn({
        let (edge, slot) = (edge.clone(), busy.try_read().unwrap());
        async move {
            edge.pool
                .run("busy", slot, Charge::Data, move |_| go_rx.recv())
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    evict(&raw);
    let read = read_from_disk(
        edge.clone(),
        Arc::from("p"),
        project.clone(),
        f,
        0,
        SLOW_CHUNK,
    );
    let mut read = Box::pin(read);
    // One poll queues it (the budget is out of debt); then the visitor goes.
    let first = std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
    assert!(first.is_pending());
    drop(read);
    assert!(!project.in_debt());

    go_tx.send(()).unwrap();
    blocker.await.unwrap().unwrap().unwrap();
    for _ in 0..200 {
        if project.in_debt() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the abandoned read ran from disk unpaid");
}

#[tokio::test]
async fn every_pool_job_pays_for_what_the_disk_read() {
    let h = Hosting::new("read-metered");
    let edge = edge(&h, bytes_only(1024 * 1024));
    let len = 8 * 1024 * 1024;
    let (f, _, raw) = file(&h, "f", len);
    let project = edge.limits.project("p");
    let run = |kind| {
        let job = read_all(f.clone());
        edge.pool.run("p", project.try_read().unwrap(), kind, job)
    };
    // From the page cache: the disk read nothing, so nothing is owed.
    warm(&raw);
    assert_eq!(run(Charge::Metadata).await, Some(len as u64));
    assert_eq!(project.debt_wait(), Duration::ZERO);
    // From disk: 8 MiB against a 1 MiB/s budget is seconds owed.
    evict(&raw);
    assert_eq!(run(Charge::Metadata).await, Some(len as u64));
    let owed = project.debt_wait();
    assert!(
        owed > Duration::from_secs(4),
        "the disk read wasn't charged: {owed:?}"
    );
}

#[tokio::test]
async fn metadata_counts_an_operation_per_block_and_data_one_per_read() {
    let h = Hosting::new("read-ops");
    // Operations only: 128 a second.
    let edge = edge(
        &h,
        ReadLimitsConfig {
            project_read_bps: 0,
            project_read_iops: 128,
            ..ReadLimitsConfig::default()
        },
    );
    let (f, _, raw) = file(&h, "f", 1024 * 1024);
    let (data, meta) = (edge.limits.project("data"), edge.limits.project("meta"));
    for (project, kind) in [(&data, Charge::Data), (&meta, Charge::Metadata)] {
        evict(&raw);
        let job = read_all(f.clone());
        let read = edge.pool.run("p", project.try_read().unwrap(), kind, job);
        assert_eq!(read.await, Some(1024 * 1024));
    }
    // One read of 1 MiB is one operation; 1 MiB of metadata is 256, two seconds' worth.
    assert_eq!(data.debt_wait(), Duration::ZERO);
    let owed = meta.debt_wait();
    assert!(owed > Duration::from_millis(800), "{owed:?}");
}

#[tokio::test]
async fn a_read_from_the_page_cache_costs_nothing_and_one_from_disk_pays() {
    let h = Hosting::new("read-measured");
    let edge = edge(&h, bytes_only(SLOW_CHUNK as u64));
    let (f, _, raw) = file(&h, "f", 4 * SLOW_CHUNK);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");
    let read = |off| read_chunk(&edge, &pid, &project, &f, off, SLOW_CHUNK);
    // Cached: no charge on either path, however much is read.
    for off in (0..4 * SLOW_CHUNK as u64).step_by(CHUNK) {
        read(off).await.unwrap();
    }
    assert_eq!(project.debt_wait(), Duration::ZERO);
    // From disk: two slow chunks against one a second is about a second owed.
    evict(&raw);
    for off in [0, SLOW_CHUNK as u64] {
        assert_eq!(
            read(off).await.unwrap().len(),
            SLOW_CHUNK,
            "read on the pool"
        );
    }
    let owed = project.debt_wait();
    assert!(
        owed > Duration::from_millis(800),
        "the disk reads weren't charged: {owed:?}"
    );
}

#[tokio::test]
async fn the_fast_path_never_starts_a_disk_read_and_a_project_in_debt_skips_it() {
    let h = Hosting::new("read-fast");
    // A budget far below one chunk: any disk read puts the project in debt.
    let edge = edge(&h, bytes_only(1024));
    let (f, _, raw) = file(&h, "f", 4 * SLOW_CHUNK);
    let project = edge.limits.project("p");
    // Evicted: the fast path declines without reading anything, so nothing is owed and the
    // pages are still not cached. (A bare `RWF_NOWAIT` read would have started reading them.)
    evict(&raw);
    assert!(try_cached(&project, &f, 0, CHUNK).unwrap().is_none());
    assert!(!project.in_debt(), "the fast path read the disk");
    std::thread::sleep(Duration::from_millis(50));
    assert!(!f.is_cached(0, 4096), "the fast path started a disk read");

    // In debt, even a cached range isn't read on the fast path: the reader takes the pool's
    // wait.
    let pid: Arc<str> = Arc::from("p");
    read_chunk(&edge, &pid, &project, &f, 0, 4096)
        .await
        .unwrap();
    assert!(project.in_debt(), "the pool's disk read wasn't charged");
    assert!(f.is_cached(0, 4096));
    let other = edge.limits.project("q");
    assert!(try_cached(&other, &f, 0, 4096).unwrap().is_some());
    assert!(try_cached(&project, &f, 0, 4096).unwrap().is_none());
}
