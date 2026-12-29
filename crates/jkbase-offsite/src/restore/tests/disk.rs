//! A restore never takes the live server's disk below its spare, and isn't refused one it fits on.

use super::super::fetch::{Staging, still_needed};
use super::super::room::{Estimate, Need, PER_FILE, Room, SPARE_BYTES, SPARE_FILES, on_disk};
use super::*;
use std::cell::Cell;
use std::time::Duration;

const BLOCK: u64 = 4096;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// A disk of `size` bytes holding the staging directory and what others put there.
struct Disk {
    staging: PathBuf,
    size: Cell<u64>,
    looks: Cell<usize>,
    /// From this look on, others have taken everything.
    full_from: Cell<usize>,
    /// The least that was ever free.
    lowest: Cell<u64>,
}

impl Disk {
    fn of(d: &Down, size: u64) -> Self {
        Self {
            staging: d.data.join("objectstore-restore/staging"),
            size: Cell::new(size),
            looks: Cell::new(0),
            full_from: Cell::new(usize::MAX),
            lowest: Cell::new(u64::MAX),
        }
    }

    fn free(&self) -> Free {
        self.looks.set(self.looks.get() + 1);
        let mut bytes = self.size.get().saturating_sub(used(&self.staging));
        if self.looks.get() >= self.full_from.get() {
            bytes = 0;
        }
        self.lowest.set(self.lowest.get().min(bytes));
        Free {
            bytes,
            files: None,
            block: BLOCK,
        }
    }

    async fn run(&self, d: &Down, copy: &BackupCopy) -> Result<Outcome> {
        let disk = |_: &Path| Ok(self.free());
        let req = Request {
            disk: &disk,
            ..request(copy)
        };
        d.run(&d.host(), req).await
    }
}

/// What the files under `dir` take. One may go while we look.
fn used(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => used(&e.path()),
            Ok(m) => on_disk(m.len(), BLOCK),
            Err(_) => 0,
        })
        .sum()
}

/// `tiny` one-byte objects and `large` of 1 MiB, copied.
async fn stored(tiny: usize, large: usize) -> (Down, BackupCopy) {
    let sizes = std::iter::repeat_n(1, tiny).chain(std::iter::repeat_n(MIB, large));
    stored_sizes(sizes.collect()).await
}

async fn stored_sizes(sizes: Vec<u64>) -> (Down, BackupCopy) {
    let mut u = up().await;
    u.r.confirm_key();
    for (n, size) in sizes.into_iter().enumerate() {
        let body = vec![n as u8; size as usize];
        u.r.put(&format!("k{n}"), &body, StorageClass::Standard)
            .await;
    }
    u.r.round().await;
    let copy = u.copy(CopySchedule::Nightly).await;
    (u.stop(), copy)
}

fn staged(d: &Down) -> Vec<String> {
    let root = d.data.join("objectstore-restore/staging").join(PROJECT);
    let mut ids = Vec::new();
    ObjectStore::local_segments(&root.join("root"), |id, _| ids.push(id.to_string())).unwrap();
    ids
}

fn estimate(parts: impl IntoIterator<Item = u64>, block: u64) -> Need {
    let mut sum = Estimate::default();
    for size in parts {
        sum.add(size, jkbase_seal::sealed_len(size).unwrap(), block);
    }
    sum.total()
}

#[test]
fn tiny_objects_count_as_the_blocks_and_inodes_they_take() {
    // A full default quota of one-byte objects: 1 MB of lengths, 4.8 GB on xfs.
    let need = estimate((0..1_000_000).map(|_| 1), BLOCK);
    assert!(need.bytes >= 4_787 * 1_000_000, "{need:?}");
    assert!(need.bytes <= 5_200 * 1_000_000, "{need:?}");
    assert_eq!(need.files, 1_000_002);
    // Another filesystem's blocks.
    let need = estimate((0..1_000).map(|_| 1), 64 << 10);
    assert!(need.bytes >= 1_000 * (64 << 10), "{need:?}");
    assert_eq!(on_disk(0, BLOCK), PER_FILE);
    assert_eq!(on_disk(BLOCK, BLOCK), BLOCK + PER_FILE);
    assert_eq!(on_disk(BLOCK + 1, BLOCK), 2 * BLOCK + PER_FILE);
}

#[test]
fn huge_objects_need_room_for_one_sealed_copy() {
    let part = 5 * GIB;
    let need = estimate([part; 100], BLOCK);
    let sealed = on_disk(jkbase_seal::sealed_len(part).unwrap(), BLOCK);
    assert_eq!(need.bytes, 100 * on_disk(part, BLOCK) + sealed);
    assert_eq!(estimate([], BLOCK), Need::default());
    // Sizes out of a copy can't wrap it round to little.
    let mut sum = Estimate::default();
    sum.add(u64::MAX, u64::MAX, BLOCK);
    sum.add(u64::MAX, 1, BLOCK);
    assert_eq!(sum.total().bytes, u64::MAX);
}

#[test]
fn room_is_what_is_left_above_the_spare() {
    let need = Need {
        bytes: 10 * MIB,
        files: 7,
    };
    let bytes = 10 * MIB + 3 * MIB + SPARE_BYTES;
    for (bytes, files, fits) in [
        (bytes, Some(SPARE_FILES + 7), true),
        (bytes, None, true),
        (bytes - 1, None, false),
        (bytes, Some(SPARE_FILES + 6), false),
    ] {
        let free = |_: &Path| {
            Ok(Free {
                bytes,
                files,
                block: BLOCK,
            })
        };
        let room = Room::new(&free, Path::new("/")).unwrap().keeping(3 * MIB);
        assert_eq!(room.has(need).unwrap(), fits, "{bytes} {files:?}");
        assert_eq!(room.ensure(need).is_ok(), fits, "{bytes} {files:?}");
        room.not_low().unwrap();
    }
}

/// btrfs reports zero inodes in all, having no fixed number: none to run out of, not none left.
/// `/proc` reports the same.
#[test]
fn a_filesystem_without_a_number_of_inodes_is_not_short_of_them() {
    assert_eq!(Free::at(Path::new("/proc")).unwrap().files, None);
    let here = tempfile::tempdir().unwrap();
    let st = jkbase_substrate::fs_room::statvfs(here.path()).unwrap();
    assert_eq!(
        Free::at(here.path()).unwrap().files.is_some(),
        st.f_files > 0
    );
}

/// The estimate against what this machine's filesystem says the same files take.
#[tokio::test]
async fn the_estimate_covers_what_real_files_take() {
    use std::os::unix::fs::MetadataExt;
    let (d, _) = stored(50, 1).await;
    let parts = BackupCopyReader::open(&ObjectStore::index_path(&d.live())).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let at = |root: &Path| Staging {
        root: root.to_path_buf(),
        scratch: root.to_path_buf(),
    };
    let block = Free::at(empty.path()).unwrap().block;
    let need = still_needed(&parts, &at(empty.path()), block).unwrap();
    let mut taken = 0;
    for p in parts.parts(None, usize::MAX).unwrap() {
        let f = ObjectStore::segment_path(&d.live(), &p.segment).unwrap();
        taken += std::fs::metadata(f).unwrap().blocks() * 512;
    }
    assert!(need.bytes >= taken, "{need:?} {taken}");
    // All of it staged already.
    let none = still_needed(&parts, &at(&d.live()), block).unwrap();
    assert_eq!(none, Need::default());
}

/// A restore is refused before its first part or finishes, and never goes below the spare: at the
/// smallest size that will do there is room for one large sealed copy at a time.
#[tokio::test]
async fn a_restore_is_refused_up_front_or_finishes_above_the_spare() {
    let (d, copy) = stored(5, 2).await;
    let want = contents(&d.live()).await;
    let index = copy.main.as_ref().unwrap().data_size;
    let parts = estimate((0..5).map(|_| 1).chain([MIB; 2]), BLOCK).bytes;
    let least = SPARE_BYTES + parts + index;

    let before = d.s3.state().gets;
    let e = Disk::of(&d, least - 1).run(&d, &copy).await.unwrap_err();
    assert!(e.to_string().contains("bytes free"), "{e:#}");
    // The index at most.
    assert!(d.s3.state().gets - before <= 1);

    // Beside the parts, the index itself.
    let disk = Disk::of(&d, least + 2 * index + 4 * BLOCK);
    disk.run(&d, &copy).await.unwrap();
    assert!(disk.lowest.get() >= SPARE_BYTES);
    assert_eq!(contents(&d.live()).await, want);
}

#[tokio::test]
async fn a_disk_others_fill_midway_stops_the_restore_and_a_rerun_finishes_it() {
    let (d, copy) = stored(40, 1).await;
    let want = contents(&d.live()).await;
    let disk = Disk::of(&d, 8 * GIB);
    disk.full_from.set(20);
    let e = disk.run(&d, &copy).await.unwrap_err();
    assert!(e.to_string().contains("run it again"), "{e:#}");
    assert!(!d.marker().exists());
    assert_eq!(contents(&d.live()).await, want);
    let there = staged(&d);
    assert!(!there.is_empty() && there.len() < 41, "{}", there.len());
    // What is staged is reused: it is no longer there to fetch.
    let ix = BackupCopyReader::open(&ObjectStore::index_path(&d.live())).unwrap();
    for p in ix.parts(None, usize::MAX).unwrap() {
        if there.contains(&p.segment) {
            lose(&d.s3, &format!("{OBJECTS}{}", p.sent.file_id));
        }
    }
    drop(ix);
    disk.full_from.set(usize::MAX);
    disk.run(&d, &copy).await.unwrap();
    assert_eq!(contents(&d.live()).await, want);
}

/// Parts can take minutes to arrive, with none starting meanwhile.
#[tokio::test]
async fn a_disk_others_fill_while_parts_are_in_flight_stops_the_restore() {
    let (d, copy) = stored(3, 0).await;
    let gets = d.s3.state().gets;
    // The index is answered, its parts never.
    d.s3.state().hang_gets_past = Some(gets + 1);
    let disk = |_: &Path| {
        let asked = d.s3.state().gets > gets + 1;
        Ok(Free {
            bytes: if asked { SPARE_BYTES / 2 } else { 8 * GIB },
            files: None,
            block: BLOCK,
        })
    };
    let req = Request {
        disk: &disk,
        ..request(&copy)
    };
    let (host, long) = (d.host(), Duration::from_secs(30));
    let e = tokio::time::timeout(long, d.refused(&host, req)).await;
    let e = e.expect("still waiting for the parts");
    assert!(e.contains("before the disk is full"), "{e}");
}

/// Room for all three opened and one sealed is room for two at once, not three.
#[tokio::test]
async fn parts_wait_for_room_beside_those_in_flight() {
    let (d, copy) = stored_sizes(vec![16 * MIB; 3]).await;
    let index = copy.main.as_ref().unwrap().data_size;
    let size = SPARE_BYTES + estimate([16 * MIB; 3], BLOCK).bytes + 3 * index;
    assert!(3 * index < 16 * MIB, "{index}");
    let gets = d.s3.state().gets;
    d.s3.state().hang_gets_past = Some(gets + 1);
    let disk = Disk::of(&d, size);
    // Well into the watch, when all that will start have.
    disk.full_from.set(10);
    let run = disk.run(&d, &copy);
    let hurry = async {
        while d.s3.state().gets - gets < 1 + 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A third part would begin by now. Then only the watch goes on, so its looks can come at once.
        tokio::time::sleep(Duration::from_millis(500)).await;
        // By hand: a paused clock stands still while a part is being opened on a blocking thread.
        tokio::time::pause();
        for _ in 0..30 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        std::future::pending::<()>().await
    };
    let e = tokio::select! {
        done = run => done.unwrap_err(),
        () = hurry => unreachable!(),
    };
    assert!(e.to_string().contains("before the disk is full"), "{e:#}");
    assert_eq!(d.s3.state().gets - gets, 1 + 2);
}

/// A deleted project's copy is fetched by its lists. Anyone can seal a record, so a list's size is checked like a part's.
#[tokio::test]
async fn a_part_list_the_disk_cant_hold_is_not_fetched() {
    let (d, copy) = stored(3, 0).await;
    let mut rec = d.record(&d.s3, &copy).await;
    let list = rec.files.iter_mut().find(|f| f.role == FileRole::PartList);
    let list = list.unwrap();
    list.inner_size = 1 << 40;
    list.sealed_size = jkbase_seal::sealed_len(list.inner_size).unwrap();
    d.recreate(TENANT);
    let forged = d.forge(&copy, &rec).await;
    let small = Disk::of(&d, 8 * GIB);
    let disk = |_: &Path| Ok(small.free());
    let req = Request {
        disk: &disk,
        ..request(&forged)
    };
    let e = d.refused(&d.recovery(), req).await;
    assert!(e.contains("bytes free"), "{e}");
}
