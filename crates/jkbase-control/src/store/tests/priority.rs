//! The store as the backup job's threads use it, at the lowest priority.

use super::*;
use jkbase_pace::priority::{io_is_idle, lower_this_thread};
use redb::{StorageBackend, backends::InMemoryBackend};
use std::io;
use std::sync::Mutex;

/// Notes for every write and sync whether it was made in the idle I/O class.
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
