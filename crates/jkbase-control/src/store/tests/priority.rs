//! The store as the backup job's threads use it, at the lowest priority.

use super::*;
use jkbase_pace::priority::{io_is_idle, lower_this_thread, watch};
use jkbase_pace::scratch::{Op, noted};
use redb::{StorageBackend, backends::InMemoryBackend};
use std::io;
use std::sync::Mutex;

/// Notes for every read, write and sync whether it was made in the idle I/O class.
#[derive(Debug, Clone, Default)]
struct Probe(Arc<InMemoryBackend>, Arc<Mutex<Vec<bool>>>);

impl Probe {
    fn note(&self) {
        self.1.lock().unwrap().push(io_is_idle());
    }

    fn noted(&self) -> Vec<bool> {
        std::mem::take(&mut self.1.lock().unwrap())
    }
}

impl StorageBackend for Probe {
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.note();
        self.0.read(offset, len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        self.note();
        self.0.sync_data(eventual)
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.note();
        self.0.write(offset, data)
    }
}

#[test]
fn a_lowered_threads_commit_is_not_idle() {
    let lane = || {
        let probe = Probe::default();
        let db = Database::builder().create_with_backend(probe.clone());
        let s = Store::start(db.unwrap()).unwrap();
        lower_this_thread().unwrap();
        probe.noted();

        s.put_keeper_state(&KeeperState::default()).unwrap();
        let noted = probe.noted();
        assert!(!noted.is_empty() && !noted.contains(&true), "{noted:?}");
        assert!(io_is_idle(), "after a commit");

        s.get_project("p").unwrap();
        assert!(io_is_idle(), "after a read");
        let read = s.db.begin_read().unwrap();
        assert!(!io_is_idle(), "while it reads");
        // The other way round than they began.
        let write = s.db.begin_write().unwrap();
        drop(read);
        assert!(!io_is_idle(), "still writing");
        write.commit().unwrap();
        assert!(io_is_idle(), "after both");
        assert!(!probe.noted().contains(&true));

        let held = s.db.begin_write().unwrap();
        assert!(!io_is_idle(), "while it holds the lock");
        drop(held);
        assert!(io_is_idle(), "after a transaction dropped");

        let failed = || -> Result<()> {
            let _txn = s.db.begin_write()?;
            anyhow::bail!("early")
        };
        failed().unwrap_err();
        assert!(io_is_idle(), "after an error");
    };
    std::thread::spawn(lane).join().unwrap();
}

/// Whoever waits for the store's writer lock too gets it no later for that.
#[test]
fn a_lowered_thread_waits_for_the_writer_lock_at_normal_priority() {
    let db = Database::builder().create_with_backend(InMemoryBackend::new());
    let s = Arc::new(Store::start(db.unwrap()).unwrap());
    let theirs = s.clone();
    let held = s.db.begin_write().unwrap();
    assert!(watch::waits_at_normal(held, move || {
        theirs.put_keeper_state(&KeeperState::default()).unwrap();
    }));
}

#[test]
fn a_lowered_threads_snapshot_is_not_idle() {
    let lane = || {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe::default();
        let db = Database::builder().create_with_backend(probe.clone());
        let s = Store::start(db.unwrap()).unwrap();
        lower_this_thread().unwrap();
        probe.noted();
        noted();

        let at = dir.path().join("snapshot");
        s.snapshot_to(&at).unwrap();
        s.snapshot_to(&at).unwrap_err();
        assert!(!probe.noted().contains(&true), "reading the store");
        let ops = noted();
        assert!(ops.iter().all(|(_, idle)| !idle), "{ops:?}");
        assert!(ops.iter().any(|(op, _)| *op == Op::Create));
        assert!(ops.iter().any(|(op, _)| *op == Op::Write));
        stamp_snapshot(&at, 7).unwrap();
        let ops = noted();
        assert!(!ops.is_empty() && ops.iter().all(|(_, idle)| !idle));
        assert!(io_is_idle(), "after it");
    };
    std::thread::spawn(lane).join().unwrap();
}

/// A group's booking, granted or refused: the refusal lets go of the lock without a commit.
#[test]
fn a_lowered_threads_group_booking_is_not_idle() {
    let lane = || {
        let probe = Probe::default();
        let db = Database::builder().create_with_backend(probe.clone());
        let s = Store::start(db.unwrap()).unwrap();
        project(&s, "p", "t");
        lower_this_thread().unwrap();
        for (bytes, booked) in [(1, Reserve::Granted), (u64::MAX / 4, Reserve::Refused)] {
            probe.noted();
            let ask = Usage { bytes, files: 2 };
            let owner = LedgerOwner::Tenant("t");
            let got = s.reserve_backup_together(owner, ask, 1).unwrap();
            assert_eq!(got, booked);
            let noted = probe.noted();
            assert_eq!(noted.is_empty(), booked == Reserve::Refused, "{noted:?}");
            assert!(!noted.contains(&true), "{noted:?}");
            assert!(io_is_idle(), "after it");
        }
    };
    std::thread::spawn(lane).join().unwrap();
}

/// Taking an upload back out of the tail, which moves its owner's level too.
#[test]
fn a_lowered_threads_taking_back_is_not_idle() {
    let lane = || {
        let probe = Probe::default();
        let db = Database::builder().create_with_backend(probe.clone());
        let s = Store::start(db.unwrap()).unwrap();
        project(&s, "p", "t");
        let g = s.project_generation("p").unwrap().unwrap();
        let entry = TailEntry {
            file_id: "f",
            bytes: 1,
            sent_unix: 1,
        };
        s.add_backup_tail("p", &g, &[entry], 1).unwrap();
        lower_this_thread().unwrap();
        probe.noted();
        assert_eq!(s.take_back_tail("p", &g, &[("f", 1)], 1).unwrap(), Some(1));
        let noted = probe.noted();
        assert!(!noted.is_empty() && !noted.contains(&true), "{noted:?}");
        assert!(io_is_idle(), "after it");
    };
    std::thread::spawn(lane).join().unwrap();
}
