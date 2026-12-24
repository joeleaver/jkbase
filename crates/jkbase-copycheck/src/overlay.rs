//! A redb file on a read-only drive, with whatever redb writes going to a scratch file: opening
//! a database writes its header, and a second whole copy of a large index would double the disk
//! a check needs.

use redb::StorageBackend;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::FileExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const BLOCK: u64 = 4096;

/// Set once a drive failed: what redb then says is about the machine, not the copy.
pub static DRIVE_FAILED: AtomicBool = AtomicBool::new(false);

fn drive<T>(r: Result<T>) -> Result<T> {
    r.inspect_err(|_| DRIVE_FAILED.store(true, Ordering::Relaxed))
}

#[derive(Debug)]
struct State {
    len: u64,
    /// How much of the drive still shows: less than its length once the file was cut.
    base_len: u64,
    /// One bit per block that is in `top`.
    written: Vec<u64>,
}

#[derive(Debug)]
pub struct Overlay {
    base: File,
    /// Sparse; a block lies where it would in the file.
    top: File,
    state: Mutex<State>,
}

impl Overlay {
    pub fn new(base: File, len: u64, top: File) -> Self {
        Self {
            base,
            top,
            state: Mutex::new(State {
                len,
                base_len: len,
                written: Vec::new(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `out.len()` bytes at `at`, all in one block.
    fn read_in_block(&self, s: &State, at: u64, out: &mut [u8]) -> Result<()> {
        if s.has(at / BLOCK) {
            return drive(self.top.read_exact_at(out, at));
        }
        let shown = s.base_len.saturating_sub(at).min(out.len() as u64) as usize;
        let (from_base, past) = out.split_at_mut(shown);
        past.fill(0);
        drive(self.base.read_exact_at(from_base, at))
    }

    fn put_in_block(&self, s: &mut State, at: u64, data: &[u8]) -> Result<()> {
        let (n, from) = (at / BLOCK, (at % BLOCK) as usize);
        let mut block = [0; BLOCK as usize];
        if data.len() < block.len() {
            self.read_in_block(s, n * BLOCK, &mut block)?;
        }
        block[from..from + data.len()].copy_from_slice(data);
        drive(self.top.write_all_at(&block, n * BLOCK))?;
        s.set(n);
        Ok(())
    }
}

impl State {
    fn has(&self, n: u64) -> bool {
        let word = self.written.get((n / 64) as usize);
        word.is_some_and(|w| w >> (n % 64) & 1 == 1)
    }

    fn set(&mut self, n: u64) {
        let i = (n / 64) as usize;
        if self.written.len() <= i {
            self.written.resize(i + 1, 0);
        }
        self.written[i] |= 1 << (n % 64);
    }
}

/// `len` bytes at `at` as (offset, length) pieces that each stay in one block.
fn pieces(at: u64, len: usize) -> impl Iterator<Item = (u64, usize)> {
    let end = at + len as u64;
    let mut at = at;
    std::iter::from_fn(move || {
        let n = (BLOCK - at % BLOCK).min(end - at);
        let piece = (n > 0).then_some((at, n as usize));
        at += n;
        piece
    })
}

fn inside(at: u64, len: usize, end: u64) -> Result<()> {
    match at.checked_add(len as u64) {
        Some(e) if e <= end => Ok(()),
        _ => Err(Error::new(ErrorKind::UnexpectedEof, "past the end")),
    }
}

impl StorageBackend for Overlay {
    fn len(&self) -> Result<u64> {
        Ok(self.state().len)
    }

    fn read(&self, at: u64, len: usize) -> Result<Vec<u8>> {
        let s = self.state();
        inside(at, len, s.len)?;
        let mut out = vec![0; len];
        for (o, n) in pieces(at, len) {
            let i = (o - at) as usize;
            self.read_in_block(&s, o, &mut out[i..i + n])?;
        }
        Ok(out)
    }

    fn set_len(&self, len: u64) -> Result<()> {
        let mut s = self.state();
        if len < s.len {
            // Were it to grow again, what was cut must read as zeros.
            if !len.is_multiple_of(BLOCK) {
                let zeros = vec![0; (BLOCK - len % BLOCK) as usize];
                self.put_in_block(&mut s, len, &zeros)?;
            }
            s.base_len = s.base_len.min(len);
            let first = len.div_ceil(BLOCK);
            s.written.truncate(first.div_ceil(64) as usize);
            if !first.is_multiple_of(64)
                && let Some(w) = s.written.get_mut((first / 64) as usize)
            {
                *w &= (1 << (first % 64)) - 1;
            }
        }
        s.len = len;
        Ok(())
    }

    /// Nothing outlives the VM.
    fn sync_data(&self, _eventual: bool) -> Result<()> {
        Ok(())
    }

    fn write(&self, at: u64, data: &[u8]) -> Result<()> {
        let mut s = self.state();
        inside(at, data.len(), s.len)?;
        for (o, n) in pieces(at, data.len()) {
            let i = (o - at) as usize;
            self.put_in_block(&mut s, o, &data[i..i + n])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over(base: &[u8]) -> Overlay {
        let f = tempfile::tempfile().unwrap();
        f.write_all_at(base, 0).unwrap();
        Overlay::new(f, base.len() as u64, tempfile::tempfile().unwrap())
    }

    /// Beside a plain vector, through writes, cuts and growth of awkward sizes.
    #[test]
    fn it_reads_as_the_file_it_stands_for() {
        let mut want: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let o = over(&want);
        let mut seed = 7u64;
        let mut next = |below: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        for step in 0..3000 {
            match next(8) {
                0 => {
                    let len = next(60_000);
                    o.set_len(len as u64).unwrap();
                    want.resize(len, 0);
                }
                1..=3 if !want.is_empty() => {
                    let at = next(want.len());
                    let n = next((want.len() - at).min(9000) + 1);
                    let data = vec![step as u8; n];
                    o.write(at as u64, &data).unwrap();
                    want[at..at + n].copy_from_slice(&data);
                }
                _ => {
                    let at = next(want.len() + 1);
                    let n = next(want.len() - at + 1);
                    assert_eq!(o.read(at as u64, n).unwrap(), want[at..at + n], "{step}");
                }
            }
        }
        assert_eq!(o.len().unwrap(), want.len() as u64);
        assert!(o.read(want.len() as u64, 1).is_err());
        assert!(o.read(u64::MAX, 1).is_err());
    }

    #[test]
    fn a_database_is_changed_over_it_and_not_below() {
        const T: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("t");
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("db");
        let put = |db: &redb::Database, n: u64| {
            let w = db.begin_write().unwrap();
            for i in 0..n {
                let row = [i as u8; 700];
                w.open_table(T).unwrap().insert(i, row.as_slice()).unwrap();
            }
            w.commit().unwrap();
        };
        put(&redb::Database::create(&at).unwrap(), 500);
        let before = std::fs::read(&at).unwrap();
        let open = |top: &File| {
            let top = top.try_clone().unwrap();
            let o = Overlay::new(File::open(&at).unwrap(), before.len() as u64, top);
            redb::Builder::new().create_with_backend(o).unwrap()
        };
        let mut db = open(&tempfile::tempfile().unwrap());
        assert!(db.check_integrity().unwrap());
        put(&db, 9000);
        assert!(db.check_integrity().unwrap());
        drop(db);
        assert!(std::fs::read(&at).unwrap() == before);
    }
}
