//! Reading under the read limits: the bytes are right on both paths, and one project's disk
//! budget slows only that project.

use super::Hosting;
use crate::edge::read::{SLOW_CHUNK, read_chunk, read_from_disk, try_cached};
use crate::edge::{EdgeConfig, EdgeInner, EdgeMode, ReadLimitsConfig, StaticEdge};
use jkbase_common::served_deployment::ServedDeployments;
use std::fs::File;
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

fn file(h: &Hosting, name: &str, len: usize) -> (Arc<File>, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let path = h.dir.join(name);
    std::fs::write(&path, &bytes).unwrap();
    (Arc::new(File::open(path).unwrap()), bytes)
}

#[tokio::test]
async fn both_paths_read_the_right_bytes() {
    let h = Hosting::new("read-bytes");
    let edge = edge(&h, ReadLimitsConfig::default());
    let (f, bytes) = file(&h, "f", SLOW_CHUNK + 1000);
    let pid: Arc<str> = Arc::from("p");
    let project = edge.limits.project("p");

    // Just written, so cached: the probe answers without the pool.
    let hit = try_cached(&f, 10, 100)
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
    assert!(try_cached(&f, end, 10).is_err());
    assert!(
        read_chunk(&edge, &pid, &project, &f, end, 10)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn one_projects_budget_slows_only_that_project() {
    let h = Hosting::new("read-budget");
    // One slow chunk a second: the first is the bucket's burst, the second waits a second.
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
    let (hog, other) = tokio::join!(read("hog", SLOW_CHUNK as u64), async {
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
