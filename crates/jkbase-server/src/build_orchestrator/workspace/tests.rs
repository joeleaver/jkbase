//! The job's ledger and its write ops: every write charged before it is made and refused past
//! what the job's admission reserved, the survey that sizes that admission equal to what the
//! unpack charges, a gzip bomb refused before it is written, a target's writes capped and
//! charged to the job, teardown deleting before it releases, and progressive release never
//! going below what exists.

use super::*;
use crate::build_disk_budget::BuildDiskBudget;
use std::io::Read as _;

fn root(name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("jkb-ws-{name}-{n}"))
}

/// A job over `root` holding `held` bytes of `budget` (its two roots take two blocks of it).
fn job_holding(root: &Path, budget: &BuildDiskBudget, held: u64) -> Arc<JobDisk> {
    JobDisk::for_test_with(root, budget, held, None)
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

/// Blocker 1: a gzip bomb in an upload is refused by the survey, in memory, as soon as its
/// unpack would pass the project's storage quota; and an unpack into a job stops at what the
/// job's admission reserved, refused before the entry that would pass it writes a byte.
#[tokio::test(flavor = "multi_thread")]
async fn a_gzip_bomb_is_refused_before_it_is_written() {
    // 256 MiB of zeros in a few KiB of gzip.
    let bomb = tar_gz_of(&[("small.txt", 10), ("big.bin", 256 << 20)]);
    assert!(bomb.len() < 1 << 20);
    let err = unpack::survey(&bomb[..], 1 << 20, "the uploaded source").unwrap_err();
    assert!(format!("{err:#}").contains("storage quota"), "{err:#}");

    let dir = root("bomb");
    let budget = BuildDiskBudget::unlimited();
    let job = job_holding(&dir, &budget, 2 * BLOCK + (1 << 20));
    let j = job.clone();
    let err = tokio::task::spawn_blocking(move || {
        let src = j.workspace().join("src");
        ops::create_dir_all(&mut &*j, &src)?;
        unpack::unpack_tar_gz(&mut &*j, &bomb[..], &src, "the uploaded source")
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(format!("{err:#}").contains("reserved"), "{err:#}");
    let src = job.workspace().join("src");
    assert!(src.join("small.txt").exists());
    assert!(
        !src.join("big.bin").exists(),
        "refused before a byte of it was written"
    );
    assert!(allocated(job.workspace()) <= 1 << 20);
    assert_eq!(
        budget.held(),
        2 * BLOCK + (1 << 20),
        "never more than the admission"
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
    let mut w = TargetWrites::new(job.clone(), 32 * BLOCK);
    assert!(unpack::unpack_tar_gz(&mut w, &tar_gz_of(&files)[..], &dest, "t").is_err());
    let mut w = TargetWrites::new(job.clone(), 64 * BLOCK);
    let fresh = job.workspace().join("y");
    std::fs::create_dir(&fresh).unwrap();
    unpack::unpack_tar_gz(&mut w, &tar_gz_of(&files)[..], &fresh, "t").unwrap();
    assert_eq!(w.charged(), 64 * BLOCK);
    // No directory entries in the archive: `a` and `a/b` are made implicitly, and charged.
    let mut w = TargetWrites::new(job.clone(), 1 << 20);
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

#[test]
fn a_charge_past_the_jobs_reservation_is_refused_and_takes_nothing() {
    let dir = root("held");
    let budget = BuildDiskBudget::unlimited();
    let job = job_holding(&dir, &budget, 4 * BLOCK);
    let mut c = &*job;
    c.charge(BLOCK, "a").unwrap();
    let err = c.charge(2 * BLOCK, "b").unwrap_err();
    assert!(format!("{err:#}").contains("reserved"), "{err:#}");
    assert_eq!(
        (job.charged(), job.held()),
        (3 * BLOCK, 4 * BLOCK),
        "a refused charge takes nothing"
    );
    c.refund(BLOCK);
    c.charge(2 * BLOCK, "b").unwrap();
    assert_eq!(
        budget.held(),
        4 * BLOCK,
        "the job never asks the budget for more"
    );
    drop(job);
    assert_eq!(budget.held(), 0, "released once the trees are gone");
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
    let mut w = TargetWrites::new(job.clone(), 1 << 20);
    let to = job.staged().join("_layers/app.erofs");
    ops::link_foreign(&mut w, &cached, &to).unwrap();
    assert_eq!(
        w.charged(),
        BLOCK + file_cost(10_000),
        "its directory, then the whole file"
    );
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    assert_eq!(ino(&to), ino(&cached), "linked, not copied");
    let mut small = TargetWrites::new(job.clone(), BLOCK);
    assert!(ops::link_foreign(&mut small, &cached, &job.staged().join("b")).is_err());
    assert!(!job.staged().join("b").exists());
    drop((w, small, job));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A target's writes are capped at its output drive's size and charged to the job, which holds
/// them until teardown.
#[test]
fn a_targets_writes_are_capped_and_charged_to_the_job() {
    let dir = root("target");
    let job = JobDisk::for_test(&dir);
    let before = job.charged();
    let mut w = TargetWrites::new(job.clone(), 10 * BLOCK);
    w.charge(3 * BLOCK, "x").unwrap();
    w.refund(BLOCK);
    let err = w.charge(9 * BLOCK, "the app layer").unwrap_err();
    assert!(format!("{err:#}").contains("output drive"), "{err:#}");
    assert_eq!(w.left(), 8 * BLOCK);
    drop(w);
    assert_eq!(
        job.charged(),
        before + 2 * BLOCK,
        "what was written stays charged to the job"
    );
    drop(job);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn teardown_deletes_the_trees_before_it_releases() {
    let dir = root("teardown");
    let budget = BuildDiskBudget::unlimited();
    let job = JobDisk::for_test_with(&dir, &budget, 1 << 20, None);
    std::fs::write(job.workspace().join("f"), b"x").unwrap();
    std::fs::write(job.staged().join("g"), b"y").unwrap();
    let (ws, staged) = (job.workspace().to_path_buf(), job.staged().to_path_buf());
    job.close(false).await;
    assert!(!ws.exists() && !staged.exists());
    assert_eq!(budget.held(), 0);

    // Handed back: the staged tree stays (the deploy path's storage quota takes it over).
    let job = JobDisk::for_test_with(&dir, &budget, 1 << 20, None);
    std::fs::write(job.staged().join("g"), b"y").unwrap();
    let (ws, staged) = (job.workspace().to_path_buf(), job.staged().to_path_buf());
    job.close(true).await;
    assert!(!ws.exists() && staged.join("g").exists());
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.tar.gz` of one entry written with a raw header: `name` as given (tar-rs's builder
/// refuses absolute names, a hostile archive need not), of type `ty`, holding `size` zeros.
fn raw_tar_gz(name: &[u8], ty: tar::EntryType, size: u64) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let mut tar = tar::Builder::new(gz);
    let mut h = tar::Header::new_gnu();
    h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
    h.set_entry_type(ty);
    h.set_size(size);
    h.set_mode(0o644);
    h.set_cksum();
    tar.append(&h, std::io::repeat(0).take(size)).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// Blocker 1 (round 4): tar-rs strips a leading `/` and creates every parent, while the parent
/// count stopped at the root, so `/x1/a/…/f` was charged one block for any number of
/// directories. It is refused now, with nothing written.
#[test]
fn an_absolute_entry_is_refused_before_it_writes() {
    let dir = root("absolute");
    let job = JobDisk::for_test(&dir);
    let dest = job.workspace().join("x");
    std::fs::create_dir(&dest).unwrap();
    let mut w = TargetWrites::new(job.clone(), 1 << 30);
    let tgz = raw_tar_gz(b"/x1/a/a/a/f", tar::EntryType::Regular, 1);
    let err = unpack::unpack_tar_gz(&mut w, &tgz[..], &dest, "the upload").unwrap_err();
    assert!(
        format!("{err:#}").contains("not a relative path"),
        "{err:#}"
    );
    assert_eq!(w.charged(), 0);
    assert_eq!(
        std::fs::read_dir(&dest).unwrap().count(),
        0,
        "nothing created"
    );
    for name in [&b"a/../../escape"[..], b"./a/../b"] {
        let tgz = raw_tar_gz(name, tar::EntryType::Regular, 1);
        assert!(unpack::unpack_tar_gz(&mut w, &tgz[..], &dest, "t").is_err());
    }
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    drop((w, job));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deep path charges every directory it creates, up to the depth cap; past it, it is refused
/// with nothing written. A device or FIFO entry, which tar-rs would write as a regular file of
/// the header's size, is refused too.
#[test]
fn deep_paths_are_charged_per_directory_and_capped() {
    let dir = root("deep");
    let job = JobDisk::for_test(&dir);
    let dest = job.workspace().join("x");
    std::fs::create_dir(&dest).unwrap();
    let deep = |n: usize| "a/".repeat(n - 1) + "f";
    let mut w = TargetWrites::new(job.clone(), 1 << 30);
    let ok = deep(unpack::MAX_DEPTH);
    unpack::unpack_tar_gz(&mut w, &tar_gz_of(&[(ok.as_str(), 1)])[..], &dest, "t").unwrap();
    assert_eq!(
        w.charged(),
        unpack::MAX_DEPTH as u64 * BLOCK,
        "one block of data and one per created parent"
    );
    let too_deep = deep(unpack::MAX_DEPTH + 1);
    let fresh = job.workspace().join("y");
    std::fs::create_dir(&fresh).unwrap();
    let before = w.charged();
    let err = unpack::unpack_tar_gz(
        &mut w,
        &tar_gz_of(&[(too_deep.as_str(), 1)])[..],
        &fresh,
        "t",
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("deep"), "{err:#}");
    assert_eq!(w.charged(), before);
    assert_eq!(
        std::fs::read_dir(&fresh).unwrap().count(),
        0,
        "nothing created"
    );
    for ty in [
        tar::EntryType::Char,
        tar::EntryType::Fifo,
        tar::EntryType::new(b'Z'),
    ] {
        let tgz = raw_tar_gz(b"dev", ty, 1 << 20);
        let err = unpack::unpack_tar_gz(&mut w, &tgz[..], &fresh, "t").unwrap_err();
        assert!(format!("{err:#}").contains("only files"), "{err:#}");
    }
    assert_eq!(w.charged(), before);
    assert_eq!(std::fs::read_dir(&fresh).unwrap().count(), 0);
    drop((w, job));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Minor (round 4): the job knows its trees canonically, so with the data dir behind a symlink
/// a site linked from a canonicalized source dir and a staged DB file are still its own.
#[test]
fn a_symlinked_data_dir_still_owns_canonicalized_paths() {
    let dir = root("symlinked");
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
    let job = JobDisk::for_test(&dir.join("link"));
    let src = job.workspace().join("src");
    let mut c = &*job;
    ops::create_dir_all(&mut c, &src.join("public")).unwrap();
    ops::write_file(&mut c, &src.join("public/index.html"), b"hi").unwrap();
    ops::write_file(&mut c, &src.join("schema.rhype"), b"x").unwrap();
    let site = crate::build_orchestrator::manifest::resolve_in_source(&src, "public", "site")
        .unwrap()
        .unwrap();
    let staged_site = job.staged().join("_site_main");
    ops::link_tree(&mut c, &site, &staged_site, false).unwrap();
    assert!(staged_site.join("index.html").exists());
    let db = job.staged().join("_database");
    ops::create_dir_all(&mut c, &db).unwrap();
    crate::build_orchestrator::manifest::stage_db_file(&mut c, &src, "schema.rhype", &db.join("s"))
        .unwrap();
    assert!(db.join("s").exists());
    drop(job);
    let _ = std::fs::remove_dir_all(&dir);
}

/// When a target's writes end, its cap is trimmed to what it wrote, rounded up to whole
/// blocks: the rest goes back to the budget at once, the written bytes stay held.
#[test]
fn a_finished_targets_cap_is_trimmed_to_what_it_staged() {
    let dir = root("trim");
    let budget = BuildDiskBudget::unlimited();
    let job = job_holding(&dir, &budget, 100 * BLOCK);
    let base = job.charged();
    let mut w = TargetWrites::new(job.clone(), 50 * BLOCK);
    // Three blocks of artifact and a directory entry.
    w.charge(3 * BLOCK + 20, "an artifact").unwrap();
    let staged = w.charged();
    drop(w);
    let kept = 4 * BLOCK;
    assert_eq!(
        job.held(),
        100 * BLOCK - (50 * BLOCK - kept),
        "trimmed at once"
    );
    assert_eq!(budget.held(), job.held(), "and given back to the budget");
    assert_eq!(job.charged(), base + staged, "what it staged stays charged");
    // A reuse that replays nothing releases its whole cap.
    drop(TargetWrites::new(job.clone(), 10 * BLOCK));
    assert_eq!(job.held(), 100 * BLOCK - (50 * BLOCK - kept) - 10 * BLOCK);
    drop(job);
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// No release goes below what exists: `settle` keeps what is charged plus what the targets may
/// still write; a target still writing keeps its whole cap while another part gives its room
/// back; and a build input is uncharged only once the caller saw it deleted.
#[test]
fn nothing_is_released_below_the_bytes_that_exist_or_may_still_be_written() {
    let dir = root("floor");
    let budget = BuildDiskBudget::unlimited();
    let job = job_holding(&dir, &budget, 200 * BLOCK);
    // Intake wrote a file; the two target parts below may write 40 + 30 blocks.
    ops::write_file(&mut &*job, &job.workspace().join("a"), &[0u8; 5]).unwrap();
    let intake = job.charged();
    job.settle(70 * BLOCK);
    assert_eq!(
        job.held(),
        intake + 70 * BLOCK,
        "intake's unused room released"
    );
    assert_eq!(budget.held(), job.held());

    let mut writing = TargetWrites::new(job.clone(), 40 * BLOCK);
    writing.charge(10 * BLOCK, "half an artifact").unwrap();
    let mut input = TargetWrites::new(job.clone(), 30 * BLOCK);
    input.charge(4 * BLOCK, "a build input").unwrap();
    input.deleted();
    assert_eq!(
        job.held(),
        intake + 40 * BLOCK,
        "the deleted input, all of it"
    );
    writing
        .charge(30 * BLOCK, "the rest of the artifact")
        .expect("a target still writing has its whole cap");
    assert_eq!(job.held(), job.charged(), "every held byte now exists");
    drop(writing);
    assert_eq!(job.held(), intake + 40 * BLOCK, "a full cap trims nothing");
    drop(job);
    assert_eq!(budget.held(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
