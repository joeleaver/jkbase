//! Reading under the read limits: the bytes are right on both paths, one project's disk budget
//! slows only that project, and what the disk reads is what is charged. The charging tests
//! need the test directory on a real disk (not tmpfs), as CI's is.

use super::Hosting;
use crate::edge::read::{SLOW_CHUNK, read_chunk, read_from_disk, run_metered, try_cached};
use crate::edge::{EdgeConfig, EdgeInner, EdgeMode, ReadLimitsConfig, StaticEdge};
use jkbase_common::served_deployment::ServedDeployments;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn edge(h: &Hosting, limits: ReadLimitsConfig) -> Arc<EdgeInner> {
    let config = EdgeConfig {
        hosting_dir: h.dir.clone(),
        mode: EdgeMode::Serve,
        serve_projects: Default::default(),
        sample_one_in: 0,
        max_compares: 1,
        limits,
    };
    StaticEdge::new(config, ServedDeployments::default())
        .unwrap()
        .inner
}

/// A file of `len` patterned bytes, written to disk, opened `POSIX_FADV_RANDOM` as the edge
/// opens tenant files (`beneath.rs`), so a read from disk reads just what it asked for.
fn file(h: &Hosting, name: &str, len: usize) -> (Arc<File>, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let path = h.dir.join(name);
    std::fs::write(&path, &bytes).unwrap();
    let f = File::open(path).unwrap();
    f.sync_all().unwrap();
    // SAFETY: plain syscall on an open descriptor.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
    (Arc::new(f), bytes)
}

/// Drop `f`'s pages from the page cache (written back by `file`), so its next read is from disk.
fn evict(f: &File) {
    // SAFETY: plain syscall on an open descriptor.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

#[tokio::test]
async fn both_paths_read_the_right_bytes() {
    let h = Hosting::new("read-bytes");
    let edge = edge(&h, ReadLimitsConfig::default());
    let (f, bytes) = file(&h, "f", SLOW_CHUNK + 1000);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");

    // Just written, so cached: the probe answers without the pool.
    let hit = try_cached(&edge, &project, &f, 10, 100)
        .unwrap()
        .expect("a freshly written file is cached");
    assert_eq!(&hit[..], &bytes[10..110]);

    // The disk path reads at most a slow chunk, from the offset.
    let got = read_from_disk(
        edge.clone(),
        pid.clone(),
        project.clone(),
        f.clone(),
        5,
        usize::MAX,
    )
    .await
    .unwrap();
    assert_eq!(&got[..], &bytes[5..5 + SLOW_CHUNK]);
    // Short at the end of the file, and an error past it (the file shrank under a promise).
    let tail = read_from_disk(
        edge.clone(),
        pid.clone(),
        project.clone(),
        f.clone(),
        SLOW_CHUNK as u64,
        4096,
    )
    .await
    .unwrap();
    assert_eq!(&tail[..], &bytes[SLOW_CHUNK..]);
    let end = bytes.len() as u64;
    assert!(
        read_from_disk(
            edge.clone(),
            pid.clone(),
            project.clone(),
            f.clone(),
            end,
            10
        )
        .await
        .is_err()
    );
    assert!(try_cached(&edge, &project, &f, end, 10).is_err());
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
    let edge = edge(
        &h,
        ReadLimitsConfig {
            project_read_bps: SLOW_CHUNK as u64,
            project_read_iops: 0,
            ..ReadLimitsConfig::default()
        },
    );
    let (f, _) = file(&h, "f", 4 * SLOW_CHUNK);
    let read = |p: &'static str, off: u64| {
        let (edge, f) = (edge.clone(), f.clone());
        async move {
            let project = edge.limits.project(p);
            evict(&f);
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
    let cfg = ReadLimitsConfig {
        project_read_bps: SLOW_CHUNK as u64,
        project_read_iops: 0,
        ..ReadLimitsConfig::default()
    };
    let edge = edge(&h, cfg.clone());
    let (f, _) = file(&h, "f", 2 * SLOW_CHUNK);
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
    evict(&f);
    read().await.unwrap();
    evict(&f);
    read().await.unwrap();
    let owed = project.debt_wait(&cfg);
    assert!(owed > Duration::from_millis(500), "{owed:?}");
    // Visitors who give up while waiting (a disconnect, compare's deadline) add nothing.
    for _ in 0..50 {
        assert!(
            tokio::time::timeout(Duration::from_millis(2), read())
                .await
                .is_err()
        );
    }
    let after = project.debt_wait(&cfg);
    assert!(
        after <= owed,
        "50 abandoned reads ran up debt: {owed:?} -> {after:?}"
    );
}

#[tokio::test]
async fn opens_and_lookups_pay_for_what_the_disk_read() {
    let h = Hosting::new("read-metered");
    let cfg = ReadLimitsConfig {
        project_read_bps: 1024 * 1024,
        project_read_iops: 0,
        ..ReadLimitsConfig::default()
    };
    let edge = edge(&h, cfg.clone());
    let len = 8 * 1024 * 1024;
    let (f, _) = file(&h, "f", len);
    let project = edge.limits.project("p");
    let read_all = |f: Arc<File>| {
        move || {
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0u64;
            while let Ok(n) = f.read_at(&mut buf, off) {
                if n == 0 {
                    break;
                }
                off += n as u64;
            }
            off
        }
    };
    // From the page cache: the disk read nothing, so nothing is owed.
    let job = read_all(f.clone());
    let slot = project.try_read().unwrap();
    assert_eq!(
        run_metered(&edge, "p", &project, slot, job).await,
        Some(len as u64)
    );
    assert_eq!(project.debt_wait(&cfg), Duration::ZERO);
    // From disk: 8 MiB against a 1 MiB/s budget is seconds owed.
    evict(&f);
    let job = read_all(f.clone());
    let slot = project.try_read().unwrap();
    assert_eq!(
        run_metered(&edge, "p", &project, slot, job).await,
        Some(len as u64)
    );
    let owed = project.debt_wait(&cfg);
    assert!(
        owed > Duration::from_secs(4),
        "the disk read wasn't charged: {owed:?}"
    );
}

#[tokio::test]
async fn a_read_from_the_page_cache_costs_nothing_and_one_from_disk_pays() {
    let h = Hosting::new("read-measured");
    let cfg = ReadLimitsConfig {
        project_read_bps: SLOW_CHUNK as u64,
        project_read_iops: 0,
        ..ReadLimitsConfig::default()
    };
    let edge = edge(&h, cfg.clone());
    let (f, _) = file(&h, "f", 4 * SLOW_CHUNK);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");
    // Cached: no charge on either path, however much is read.
    for off in (0..4 * SLOW_CHUNK as u64).step_by(SLOW_CHUNK) {
        read_from_disk(
            edge.clone(),
            pid.clone(),
            project.clone(),
            f.clone(),
            off,
            SLOW_CHUNK,
        )
        .await
        .unwrap();
    }
    assert_eq!(project.debt_wait(&cfg), Duration::ZERO);
    // From disk: two slow chunks against one a second is about a second owed.
    evict(&f);
    for off in [0, SLOW_CHUNK as u64] {
        read_from_disk(
            edge.clone(),
            pid.clone(),
            project.clone(),
            f.clone(),
            off,
            SLOW_CHUNK,
        )
        .await
        .unwrap();
    }
    let owed = project.debt_wait(&cfg);
    assert!(
        owed > Duration::from_millis(800),
        "the disk reads weren't charged: {owed:?}"
    );
}

#[tokio::test]
async fn a_probe_that_misses_pays_and_a_project_in_debt_does_not_probe() {
    let h = Hosting::new("read-probe");
    // A budget far below one probe's read: any disk read puts the project in debt.
    let cfg = ReadLimitsConfig {
        project_read_bps: 1024,
        project_read_iops: 0,
        ..ReadLimitsConfig::default()
    };
    let edge = edge(&h, cfg.clone());
    let (f, _) = file(&h, "f", 4 * SLOW_CHUNK);
    let project = edge.limits.project("p");
    // `RWF_NOWAIT` misses, but starts reading its range first: that read is charged.
    evict(&f);
    assert!(!project.in_debt(&cfg));
    let _ = try_cached(&edge, &project, &f, 0, 64 * 1024).unwrap();
    assert!(
        project.in_debt(&cfg),
        "the probe's disk read wasn't charged"
    );
    // In debt, even a cached range isn't probed: the reader takes the slow path's wait.
    f.read_at(&mut [0u8; 4096], 0).unwrap();
    let other = edge.limits.project("q");
    assert!(try_cached(&edge, &other, &f, 0, 4096).unwrap().is_some());
    assert!(try_cached(&edge, &project, &f, 0, 4096).unwrap().is_none());
}
