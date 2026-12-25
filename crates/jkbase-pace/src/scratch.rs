//! Scratch files of background work: copies of stores, sealed files on their way out. Made, written
//! and removed so that nobody else's commit waits for them.
//!
//! - **At normal priority** ([`Normal`]), all that changes the file system: in the idle class a
//!   write would be waited for with its bit of the RAID's bitmap or its journal handle held.
//! - **Never synced.** A crash throws them away (whoever owns the directory empties it at the next
//!   start), so nothing is owed to the disk, and a sync would make everybody's journal commit and
//!   the disk's cache flush part of it. One removed soon enough is never written at all.
//! - **Never much waiting to be written.** Left alone, a large file would pile up in memory until the
//!   kernel writes it in one go, in front of tenants. So each time [`PIECE`] bytes were written they
//!   are put on the disk, and waited for, before the next: one piece of a file is on its way at a
//!   time, and writing goes no faster than a disk that others use too.
//!
//! There is no wait for [`crate::ReadLimit`] here: a snapshot writes its copy with a read
//! transaction open on a live store, which grows for as long (docs/cold-storage-tier-design.md).

use crate::priority::{DropAtNormal, Normal};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Most of a file that waits to be written: some 40 ms of a hard disk's time.
pub const PIECE: u64 = 4 << 20;

/// What is done to a scratch file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Create,
    Write,
    Resize,
    /// Written pages put on the disk.
    Settle,
    Link,
    Remove,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static NOTED: std::cell::RefCell<Vec<(Op, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What this thread did to scratch files since it last asked, and whether in the idle I/O class.
#[cfg(any(test, feature = "test-support"))]
pub fn noted() -> Vec<(Op, bool)> {
    NOTED.take()
}

fn note(_op: Op) {
    #[cfg(any(test, feature = "test-support"))]
    NOTED.with_borrow_mut(|n| n.push((_op, crate::priority::io_is_idle())));
}

/// A new file at `path`, mode 0600 whatever the umask, never one that is there.
pub fn create(path: &Path) -> io::Result<File> {
    let _normal = Normal::enter();
    note(Op::Create);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|f| f.set_permissions(Permissions::from_mode(0o600)).map(|()| f))
}

/// What `make` makes with a name of its own: a temp file or directory, which goes when dropped.
pub fn temp<T, E>(make: impl FnOnce() -> Result<T, E>) -> Result<DropAtNormal<T>, E> {
    let _normal = Normal::enter();
    note(Op::Create);
    Ok(DropAtNormal::new(make()?))
}

/// Give `from` the name `to` as well, never replacing a file.
pub fn link(from: &Path, to: &Path) -> io::Result<()> {
    let _normal = Normal::enter();
    note(Op::Link);
    std::fs::hard_link(from, to)
}

pub fn remove(path: &Path) -> io::Result<()> {
    let _normal = Normal::enter();
    note(Op::Remove);
    std::fs::remove_file(path)
}

/// A scratch file being written (module docs). Read it as any other.
#[derive(Debug)]
pub struct ScratchFile {
    file: File,
    /// Bytes written since the last [`settle`](Self::settle).
    waiting: AtomicU64,
}

impl ScratchFile {
    pub fn of(file: File) -> Self {
        Self {
            file,
            waiting: AtomicU64::new(0),
        }
    }

    pub fn write_all_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        let _normal = Normal::enter();
        note(Op::Write);
        self.file.write_all_at(data, offset)?;
        self.wrote(data.len())
    }

    pub fn set_len(&self, len: u64) -> io::Result<()> {
        let _normal = Normal::enter();
        note(Op::Resize);
        self.file.set_len(len)
    }

    fn wrote(&self, bytes: usize) -> io::Result<()> {
        let bytes = bytes as u64;
        if self.waiting.fetch_add(bytes, Relaxed) + bytes < PIECE {
            return Ok(());
        }
        self.waiting.store(0, Relaxed);
        self.settle()
    }

    /// Put on the disk what waits, and wait for it: the pages alone, no journal commit and no cache
    /// flush. An error in writing any so far is found here.
    fn settle(&self) -> io::Result<()> {
        note(Op::Settle);
        let all = libc::SYNC_FILE_RANGE_WAIT_BEFORE
            | libc::SYNC_FILE_RANGE_WRITE
            | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        // SAFETY: a plain syscall on a file that is open, no pointers. 0, 0: the whole of it.
        match unsafe { libc::sync_file_range(self.file.as_raw_fd(), 0, 0, all) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// From the file's own position on.
impl Write for ScratchFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _normal = Normal::enter();
        note(Op::Write);
        let n = self.file.write(buf)?;
        self.wrote(n)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(any(test, feature = "redb"))]
pub use db::ScratchDb;

#[cfg(any(test, feature = "redb"))]
mod db {
    use super::*;
    use redb::{DatabaseError, StorageBackend, backends::FileBackend};

    /// A scratch file as redb's storage, for `Builder::create_with_backend`. What redb syncs isn't
    /// (module docs), so it is no way to open a database anybody keeps.
    #[derive(Debug)]
    pub struct ScratchDb {
        /// Reads, and holds the lock redb takes on its file.
        file: FileBackend,
        out: ScratchFile,
    }

    impl ScratchDb {
        /// In `file`, which is empty or a database.
        pub fn new(file: File) -> Result<Self, DatabaseError> {
            let out = ScratchFile::of(file.try_clone()?);
            Ok(Self {
                file: FileBackend::new(file)?,
                out,
            })
        }

        /// The one at `path`, which must hold a database: redb would make one of an empty file.
        pub fn open(path: &Path) -> Result<Self, DatabaseError> {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            if file.metadata()?.len() == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "an empty file").into());
            }
            Self::new(file)
        }
    }

    impl StorageBackend for ScratchDb {
        fn len(&self) -> io::Result<u64> {
            self.file.len()
        }

        fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
            self.file.read(offset, len)
        }

        fn set_len(&self, len: u64) -> io::Result<()> {
            self.out.set_len(len)
        }

        fn sync_data(&self, _eventual: bool) -> io::Result<()> {
            Ok(())
        }

        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            self.out.write_all_at(data, offset)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::priority::{io_is_idle, lower_this_thread};
    use redb::{Database, ReadableTableMetadata, TableDefinition};

    fn lowered(f: impl FnOnce(&Path) + Send + 'static) {
        let run = move || {
            let dir = tempfile::tempdir().unwrap();
            lower_this_thread().unwrap();
            f(dir.path());
            assert!(io_is_idle());
        };
        std::thread::spawn(run).join().unwrap();
    }

    fn count(ops: &[(Op, bool)], op: Op) -> usize {
        ops.iter().filter(|(o, _)| *o == op).count()
    }

    #[test]
    fn nothing_is_done_to_a_file_in_the_idle_class() {
        lowered(|dir| {
            let (at, other) = (dir.join("a"), dir.join("b"));
            let mut f = ScratchFile::of(create(&at).unwrap());
            create(&at).expect_err("it is there");
            f.write_all(b"one").unwrap();
            f.write_all_at(b"two", 3).unwrap();
            f.write_all_at(&vec![7; PIECE as usize], 6).unwrap();
            f.set_len(6).unwrap();
            link(&at, &other).unwrap();
            link(&at, &other).expect_err("it is there");
            remove(&at).unwrap();
            temp(|| {
                assert!(!io_is_idle());
                tempfile::tempdir_in(dir)
            })
            .unwrap();
            assert_eq!(std::fs::read(&other).unwrap(), b"onetwo");
            let ops = noted();
            for op in [
                Op::Create,
                Op::Write,
                Op::Resize,
                Op::Settle,
                Op::Link,
                Op::Remove,
            ] {
                assert!(count(&ops, op) > 0, "{op:?}");
            }
            assert!(ops.iter().all(|(_, idle)| !idle), "{ops:?}");
        });
    }

    /// However the writes are cut, no more than a piece and one write waits.
    #[test]
    fn a_large_file_goes_to_the_disk_a_piece_at_a_time() {
        lowered(|dir| {
            let mut f = ScratchFile::of(create(&dir.join("a")).unwrap());
            let buf = vec![1; 1 << 20];
            for _ in 0..3 {
                f.write_all(&buf).unwrap();
            }
            assert_eq!(count(&noted(), Op::Settle), 0, "a small one isn't written");
            f.write_all(&buf).unwrap();
            assert_eq!(count(&noted(), Op::Settle), 1);
            for i in 0..8 {
                f.write_all_at(&buf, i << 20).unwrap();
            }
            assert_eq!(count(&noted(), Op::Settle), 2);
        });
    }

    #[test]
    fn a_database_in_one_is_whole_and_opens_again() {
        const T: TableDefinition<u64, &[u8]> = TableDefinition::new("t");
        lowered(|dir| {
            let at = dir.join("db");
            let make = |file| Database::builder().create_with_backend(ScratchDb::new(file)?);
            let db = make(create(&at).unwrap()).unwrap();
            let w = db.begin_write().unwrap();
            for i in 0..1000 {
                w.open_table(T).unwrap().insert(i, &[3; 500][..]).unwrap();
            }
            w.commit().unwrap();
            let again = ScratchDb::open(&at);
            assert!(matches!(
                again,
                Err(redb::DatabaseError::DatabaseAlreadyOpen)
            ));
            drop(db);
            let ops = noted();
            assert!(count(&ops, Op::Write) > 0 && count(&ops, Op::Settle) == 0);
            assert!(ops.iter().all(|(_, idle)| !idle));

            let again = Database::builder().create_with_backend(ScratchDb::open(&at).unwrap());
            drop(again.unwrap());
            let mut plain = Database::open(&at).unwrap();
            assert!(plain.check_integrity().unwrap());
            let r = plain.begin_read().unwrap();
            assert_eq!(r.open_table(T).unwrap().len().unwrap(), 1000);

            let empty = dir.join("empty");
            create(&empty).unwrap();
            ScratchDb::open(&empty).expect_err("not a database");
            ScratchDb::open(&dir.join("none")).expect_err("there is none");
            assert!(!dir.join("none").exists());
        });
    }
}
