use super::*;
use jkbase_common::vm_role::base_project_id;
use redb::StorageBackend;
use redb::backends::FileBackend;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const HOUR: u64 = 3600;

fn register(store: &Store, ids: &[&str]) {
    for id in ids {
        let p = serde_json::json!({ "id": id, "name": id });
        store
            .create_project(&serde_json::from_value(p).unwrap())
            .unwrap();
    }
}

/// A round of 1 of everything for each of `rows`, as their projects are now.
fn round(store: &Store, hour_epoch: u64, rows: &[&str]) -> UsageRound {
    let sample = |row: &&str| UsageSample {
        row: row.to_string(),
        generation: store.project_generation(base_project_id(row)).unwrap(),
        cpu_jiffies: 1,
        rx_bytes: 1,
        tx_bytes: 1,
        storage_bytes: 1,
        warm_seconds: 1,
        storage_download_bytes: 1,
    };
    UsageRound {
        hour_epoch,
        elapsed_secs: 60,
        samples: rows.iter().map(sample).collect(),
    }
}

/// (cpu, rx, tx, storage time, warm time, samples) of a row's hour.
fn billed(store: &Store, row: &str, hour: u64) -> Option<(u64, u64, u64, u64, u64, u32)> {
    let b = store
        .list_usage_for_project(row, hour, hour + 1)
        .unwrap()
        .pop()?;
    Some((
        b.cpu_jiffies,
        b.rx_bytes,
        b.tx_bytes,
        b.storage_byte_seconds,
        b.warm_seconds,
        b.sample_count,
    ))
}

fn times(n: u64) -> Option<(u64, u64, u64, u64, u64, u32)> {
    Some((n, n, n, 60 * n, n, n as u32))
}

/// A commit that fails loses nothing and leaves nothing half written; what it held is billed with the
/// next round, once, to the hour it was used in.
#[test]
fn a_failed_round_is_billed_with_the_next_and_once() {
    let (store, _p) = tmp_db();
    register(&store, &["a", "b"]);
    let fails = Arc::new(AtomicBool::new(false));
    store.set_commit_hook({
        let fails = fails.clone();
        move || !fails.load(SeqCst)
    });
    let mut unsaved = UnsavedUsage::default();
    for (hour, fail, a, a_db) in [
        (HOUR, false, 1, 1),
        (HOUR, true, 1, 1),
        (2 * HOUR, true, 1, 1),
        (2 * HOUR, false, 2, 2),
    ] {
        fails.store(fail, SeqCst);
        unsaved.push(round(&store, hour, &["a", "a.db", "b"]));
        assert_eq!(unsaved.save(&store).is_err(), fail);
        assert_eq!(billed(&store, "a", HOUR), times(a));
        assert_eq!(billed(&store, "a.db", HOUR), times(a_db));
    }
    assert_eq!(unsaved.rounds(), 0);
    assert_eq!(
        billed(&store, "b", 2 * HOUR),
        times(2),
        "both of the second hour's"
    );
    unsaved.save(&store).unwrap();
    assert_eq!(
        billed(&store, "b", 2 * HOUR),
        times(2),
        "nothing left to write"
    );
}

/// Sampled, then deleted before the round is written, at once or after a failed commit: neither the
/// deleted project nor the id's next owner is billed, whatever the row; others are.
#[test]
fn a_project_deleted_during_the_round_is_not_billed() {
    let (store, _p) = tmp_db();
    register(&store, &["gone", "again", "kept"]);
    let mut unsaved = UnsavedUsage::default();
    unsaved.push(round(
        &store,
        HOUR,
        &["gone", "gone.db", "again", "again.db", "kept", "kept.db"],
    ));
    for id in ["gone", "again"] {
        store.delete_project(id).unwrap();
    }
    register(&store, &["again"]);
    unsaved.push(round(&store, HOUR, &["again"]));
    unsaved.save(&store).unwrap();
    for row in ["gone", "gone.db", "again.db"] {
        assert_eq!(billed(&store, row, HOUR), None, "{row}");
    }
    assert_eq!(
        billed(&store, "again", HOUR),
        times(1),
        "its own round alone"
    );
    for row in ["kept", "kept.db"] {
        assert_eq!(billed(&store, row, HOUR), times(1), "{row}");
    }
}

/// A disk that syncs nothing while it `fails`.
#[derive(Debug)]
struct Disk {
    file: FileBackend,
    fails: Arc<AtomicBool>,
}

impl StorageBackend for Disk {
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }
    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.file.read(offset, len)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        if self.fails.load(SeqCst) {
            return Err(io::Error::other("the disk is broken"));
        }
        self.file.sync_data(eventual)
    }
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.file.write(offset, data)
    }
}

/// The store at `path`, on such a disk.
fn store_on(path: &Path, fails: Arc<AtomicBool>) -> Store {
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let file = FileBackend::new(file).unwrap();
    let disk = Disk { file, fails };
    Store::start(redb::Builder::new().create_with_backend(disk).unwrap()).unwrap()
}

/// The disk itself fails a commit. Whether that round reached it is unknown, so it must not be written
/// again: the store refuses, until it is opened anew without what this process still held.
#[test]
fn a_round_the_disk_failed_is_never_billed_twice() {
    let (_, path) = tmp_db();
    let fails = Arc::new(AtomicBool::new(false));
    let store = store_on(&path, fails.clone());
    register(&store, &["a"]);
    let mut unsaved = UnsavedUsage::default();
    unsaved.push(round(&store, HOUR, &["a"]));
    unsaved.save(&store).unwrap();
    unsaved.push(round(&store, HOUR, &["a"]));
    for disk_fails in [true, false] {
        fails.store(disk_fails, SeqCst);
        assert!(unsaved.save(&store).is_err());
        assert_eq!(unsaved.rounds(), 1);
    }
    drop(store);
    let billed = billed(&Store::open(&path).unwrap(), "a", HOUR);
    assert!(billed == times(1) || billed == times(2), "{billed:?}");
}
