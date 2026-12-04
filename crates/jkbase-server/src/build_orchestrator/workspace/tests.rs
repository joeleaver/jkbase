//! The job's ledger and its write ops: every write charged before it is made, growth by
//! admission up to the job's limit, a gzip bomb stopped at the limit with nothing more written,
//! a target's writes passing to the job, and teardown deleting before it releases.

use super::*;
use crate::build_disk_budget::{DiskSample, FixedProbe};
use std::io::Read as _;
use std::time::Duration;

fn root(name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("jkb-ws-{name}-{n}"))
}

/// A job over `root` holding only its two roots, growing by admission on `budget` up to `limit`.
fn growing_job(root: &Path, budget: &Arc<BuildDiskBudget>, limit: u64) -> Arc<JobDisk> {
    JobDisk::for_test_with(root, budget.clone(), 2 * BLOCK, limit, None)
}

/// A `.tar.gz` of `files` (path, size in zero bytes): a few KiB however large they are.
fn tar_gz_of(files: &[(&str, usize)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let mut tar = tar::Builder::new(gz);
    for (path, size) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(*size as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, path, std::io::repeat(0).take(*size as u64))
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// Bytes the files under `dir` allocate.
fn allocated(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let m = e.metadata().unwrap();
        n += m.blocks() * 512;
        if m.is_dir() {
            n += allocated(&e.path());
        }
    }
    n
}

/// Blocker 1: a gzip bomb in an upload stops at the job's limit (the project's storage quota),
/// refused before the entry that would pass it writes a byte — not unpacked whole first.
#[tokio::test(flavor = "multi_thread")]
async fn a_gzip_bomb_stops_at_the_jobs_limit_before_it_is_written() {
    let dir = root("bomb");
    let budget = Arc::new(BuildDiskBudget::unlimited());
    let job = growing_job(&dir, &budget, 1 << 20);
    // 256 MiB of zeros in a few KiB of gzip.
    let bomb = tar_gz_of(&[("small.txt", 10), ("big.bin", 256 << 20)]);
    assert!(bomb.len() < 1 << 20);
    let j = job.clone();
    let err = tokio::task::spawn_blocking(move || {
        let src = j.workspace().join("src");
        ops::create_dir_all(&mut &*j, &src)?;
        unpack::unpack_tar_gz(&mut &*j, &bomb[..], &src, "the uploaded source")
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(format!("{err:#}").contains("storage quota"), "{err:#}");
    let src = job.workspace().join("src");
    assert!(src.join("small.txt").exists());
    assert!(
        !src.join("big.bin").exists(),
        "refused before a byte of it was written"
    );
    assert!(allocated(job.workspace()) <= 1 << 20);
    assert!(
        budget.held() <= 2 * BLOCK + (1 << 20),
        "grown no further than the limit"
    );
    drop(job);
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_entry_and_every_implicit_parent_costs_a_block() {
    let dir = root("entries");
    let job = JobDisk::for_test(&dir);
    let dest = job.workspace().join("x");
    std::fs::create_dir(&dest).unwrap();
    let names: Vec<String> = (0..64).map(|i| format!("f{i}")).collect();
    let files: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), 0)).collect();
    let mut w = TargetWrites::growing(job.clone(), 32 * BLOCK);
    assert!(unpack::unpack_tar_gz(&mut w, &tar_gz_of(&files)[..], &dest, "t").is_err());
    let mut w = TargetWrites::growing(job.clone(), 64 * BLOCK);
    let fresh = job.workspace().join("y");
    std::fs::create_dir(&fresh).unwrap();
    unpack::unpack_tar_gz(&mut w, &tar_gz_of(&files)[..], &fresh, "t").unwrap();
    assert_eq!(w.charged(), 64 * BLOCK);
    // No directory entries in the archive: `a` and `a/b` are made implicitly, and charged.
    let mut w = TargetWrites::growing(job.clone(), 1 << 20);
    let nested = job.workspace().join("z");
    std::fs::create_dir(&nested).unwrap();
    unpack::unpack_tar_gz(&mut w, &tar_gz_of(&[("a/b/c.txt", 5000)])[..], &nested, "t").unwrap();
    assert_eq!(
        w.charged(),
        2 * BLOCK + 2 * BLOCK,
        "two blocks of data, two parents"
    );
    drop((w, job));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn growth_is_admitted_in_steps_and_stops_at_the_limit() {
    let dir = root("grow");
    let budget = Arc::new(BuildDiskBudget::unlimited());
    let job = growing_job(&dir, &budget, 2 * GROW_STEP);
    let j = job.clone();
    tokio::task::spawn_blocking(move || {
        let mut c = &*j;
        c.charge(BLOCK, "a")?;
        assert_eq!(j.held(), 2 * BLOCK + GROW_STEP, "one step, not one block");
        c.charge(GROW_STEP, "b")?;
        assert_eq!(
            j.held(),
            2 * BLOCK + 2 * GROW_STEP,
            "the last step is what's left"
        );
        let err = c.charge(GROW_STEP, "c").unwrap_err();
        assert!(format!("{err:#}").contains("storage quota"), "{err:#}");
        assert_eq!(
            j.charged(),
            3 * BLOCK + GROW_STEP,
            "a refused charge takes nothing"
        );
        anyhow::Ok(())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(budget.held(), 2 * BLOCK + 2 * GROW_STEP);
    drop(job);
    assert_eq!(budget.held(), 0, "released once the trees are gone");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_growth_the_host_cannot_make_room_for_is_refused_and_charges_nothing() {
    let dir = root("full");
    // 1 MiB of room: a 64 MiB step never fits.
    let budget = Arc::new(BuildDiskBudget::with_resample(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 1 << 20,
            reserve_bytes: 0,
        }))),
        Duration::from_secs(5),
        Duration::from_millis(10),
    ));
    let job = growing_job(&dir, &budget, u64::MAX);
    let j = job.clone();
    let err = tokio::task::spawn_blocking(move || {
        let r = (&*j).charge(BLOCK, "a file");
        assert_eq!((j.held(), j.charged()), (2 * BLOCK, 2 * BLOCK));
        r
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("unpacked source and staged files"),
        "{err:#}"
    );
    assert_eq!(budget.held(), 2 * BLOCK);
    drop(job);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writes_outside_the_jobs_trees_are_refused() {
    let dir = root("owns");
    let job = JobDisk::for_test(&dir);
    let mut c = &*job;
    for bad in [
        dir.join("elsewhere"),
        job.workspace().to_path_buf(),
        job.workspace().join("../escape"),
        job.staged().join("a/../../escape"),
    ] {
        assert!(
            ops::write_file(&mut c, &bad, b"x").is_err(),
            "{}",
            bad.display()
        );
    }
    assert!(!dir.join("elsewhere").exists() && !dir.join("escape").exists());
    ops::write_file(&mut c, &job.staged().join("a/ok"), b"x").unwrap();
    drop(job);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_untarred_tree_is_moved_into_place_with_the_filters() {
    let dir = root("move");
    let job = JobDisk::for_test(&dir);
    let (src, dst) = (job.workspace().join("tree"), job.staged().to_path_buf());
    std::fs::create_dir_all(src.join("assets")).unwrap();
    std::fs::create_dir_all(src.join("node_modules/x")).unwrap();
    std::fs::create_dir_all(src.join("_functions")).unwrap();
    std::fs::write(src.join("index.html"), b"hi").unwrap();
    std::fs::write(src.join("assets/app.js"), b"js").unwrap();
    std::fs::write(src.join("jkbase.toml"), b"x").unwrap();
    std::fs::write(src.join("node_modules/x/i.js"), b"x").unwrap();
    std::fs::write(src.join("_functions/f.json"), b"{}").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", src.join("leak")).unwrap();
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = ino(&src.join("index.html"));

    ops::move_tree(&mut &*job, &src, &dst, true).unwrap();
    assert_eq!(ino(&dst.join("index.html")), before, "renamed, not copied");
    assert!(!src.join("index.html").exists());
    assert_eq!(std::fs::read(dst.join("assets/app.js")).unwrap(), b"js");
    for skipped in ["jkbase.toml", "node_modules", "_functions", "leak"] {
        assert!(
            std::fs::symlink_metadata(dst.join(skipped)).is_err(),
            "{skipped}"
        );
    }
    drop(job);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file the job doesn't hold (a build-cache entry the cache may prune) is linked, never
/// copied, and charged its whole size: the link may end up the only name for those bytes.
#[test]
fn a_foreign_link_is_charged_the_whole_file() {
    let dir = root("foreign");
    let job = JobDisk::for_test(&dir.join("job"));
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    let cached = dir.join("cache/app.erofs");
    std::fs::write(&cached, vec![7u8; 10_000]).unwrap();
    let mut w = TargetWrites::growing(job.clone(), 1 << 20);
    let to = job.staged().join("_layers/app.erofs");
    ops::link_foreign(&mut w, &cached, &to).unwrap();
    assert_eq!(
        w.charged(),
        BLOCK + file_cost(10_000),
        "its directory, then the whole file"
    );
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    assert_eq!(ino(&to), ino(&cached), "linked, not copied");
    let mut small = TargetWrites::growing(job.clone(), BLOCK);
    assert!(ops::link_foreign(&mut small, &cached, &job.staged().join("b")).is_err());
    assert!(!job.staged().join("b").exists());
    drop((w, small, job));
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a target writes from its build VM's collection allowance passes to the job, which
/// holds it until teardown; the rest of the allowance is released with the target.
#[test]
fn a_targets_writes_pass_to_the_job_and_the_rest_is_released() {
    let dir = root("funded");
    let job = JobDisk::for_test(&dir);
    let vm_budget = BuildDiskBudget::unlimited();
    let mut w = TargetWrites::funded(job.clone(), vm_budget.reserve_now("t", 10 * BLOCK).unwrap());
    let before = job.held();
    w.charge(3 * BLOCK, "x").unwrap();
    w.refund(BLOCK);
    let err = w.charge(9 * BLOCK, "the app layer").unwrap_err();
    assert!(format!("{err:#}").contains("output drive"), "{err:#}");
    drop(w);
    assert_eq!(
        vm_budget.held(),
        2 * BLOCK,
        "what was written stays reserved"
    );
    assert_eq!(job.held(), before + 2 * BLOCK, "held by the job");
    drop(job);
    assert_eq!(vm_budget.held(), 0, "until the job's trees are gone");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn teardown_deletes_the_trees_before_it_releases() {
    let dir = root("teardown");
    let budget = Arc::new(BuildDiskBudget::unlimited());
    let job = JobDisk::for_test_with(&dir, budget.clone(), 1 << 20, 0, None);
    std::fs::write(job.workspace().join("f"), b"x").unwrap();
    std::fs::write(job.staged().join("g"), b"y").unwrap();
    let (ws, staged) = (job.workspace().to_path_buf(), job.staged().to_path_buf());
    job.close(false).await;
    assert!(!ws.exists() && !staged.exists());
    assert_eq!(budget.held(), 0);

    // Handed back: the staged tree stays (the deploy path's storage quota takes it over).
    let job = JobDisk::for_test_with(&dir, budget.clone(), 1 << 20, 0, None);
    std::fs::write(job.staged().join("g"), b"y").unwrap();
    let (ws, staged) = (job.workspace().to_path_buf(), job.staged().to_path_buf());
    job.close(true).await;
    assert!(!ws.exists() && staged.join("g").exists());
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
