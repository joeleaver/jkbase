//! Index snapshots for the off-host backup, and the sequence bump after a restore.
//!
//! redb has no online-backup API, and copying the file under a live database can catch a
//! half-written commit. A snapshot instead opens ONE read transaction — an MVCC view of a
//! single committed state that writers never change and never wait on — and copies every
//! table of [`for_each_table!`] row by row into a fresh database, reading the swap
//! sequence number from that same transaction. So the copy holds exactly the swaps
//! numbered at or below the number returned, and no write lock is held at any point:
//! reads and writes on the live index carry on throughout.

use super::mover::SWAP_SEQ;
use super::*;
use redb::{Key, MultimapTableHandle, ReadTransaction, TableHandle, Value};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Distinguishes temp files of concurrent snapshots in one process.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

macro_rules! table_names {
    (; $($t:ident),*) => { [$($t.name()),*] };
}

macro_rules! copy_tables {
    ($r:ident, $w:ident; $($t:ident),*) => {$( copy_table(&$r, &$w, $t)?; )*};
}

impl Index {
    /// Write a consistent copy of the index to `dst` and return the
    /// [`index_seq`](Self::index_seq) it contains (module docs for why it is consistent).
    /// `dst` is never replaced: an existing path is refused. The copy is built in a 0600
    /// temp file beside `dst`, fsynced, hard-linked into place (which fails rather than
    /// overwrite) and the directory fsynced, so `dst` either is absent or a whole,
    /// durable index.
    pub fn snapshot_to(&self, dst: &Path) -> Result<u64> {
        if dst.symlink_metadata().is_ok() {
            return Err(exists(dst));
        }
        let name = dst
            .file_name()
            .ok_or_else(|| ObjectError::Io(io::Error::other("snapshot path has no file name")))?;
        let dir = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let tmp = dir.join(format!(
            ".{}.tmp-{}-{}",
            name.to_string_lossy(),
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let res = self.copy_into(&tmp).and_then(|seq| {
            std::fs::hard_link(&tmp, dst).map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => exists(dst),
                _ => e.into(),
            })?;
            Ok(seq)
        });
        // Both paths name one inode once linked; on failure this drops the partial copy.
        let removed = std::fs::remove_file(&tmp);
        let seq = res?;
        removed?;
        File::open(&dir)?.sync_all()?;
        Ok(seq)
    }

    fn copy_into(&self, tmp: &Path) -> Result<u64> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp)?;
        // `mode` is masked by the umask; make it exactly 0600 whatever the umask.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let copy = redb::Builder::new().create_file(file)?;
        let r = self.db.begin_read()?;
        let known = for_each_table!(table_names!());
        for t in r.list_tables()? {
            if !known.contains(&t.name()) {
                return Err(ObjectError::Io(io::Error::other(format!(
                    "index table {} is missing from for_each_table!: refusing a partial snapshot",
                    t.name()
                ))));
            }
        }
        if let Some(t) = r.list_multimap_tables()?.next() {
            return Err(ObjectError::Io(io::Error::other(format!(
                "index multimap table {} is not copied by snapshots",
                t.name()
            ))));
        }
        let seq = r.open_table(META)?.get(SWAP_SEQ)?.map_or(0, |v| v.value());
        let w = copy.begin_write()?;
        for_each_table!(copy_tables!(r, w));
        w.commit()?;
        drop(r);
        drop(copy);
        File::open(tmp)?.sync_all()?;
        Ok(seq)
    }

    /// Raise the swap sequence number to at least `n + 1`, in one transaction. Run after
    /// restoring the index from a backup, with `n` the highest sequence number handed to
    /// [`release_local_after`](Self::release_local_after) (or read by
    /// [`index_seq`](Self::index_seq)) before the restore. A restored index rewinds its number to the
    /// backup's, so the next swap would reuse a number an earlier backup already
    /// covered, and a release with that pre-restore number would free the new swap's
    /// local copy while no off-host index yet names its remote one.
    pub fn bump_seq_past(&self, n: u64) -> Result<()> {
        let next = n
            .checked_add(1)
            .ok_or_else(|| ObjectError::Io(io::Error::other("swap sequence overflow")))?;
        self.write(|w| {
            let mut m = w.open_table(META)?;
            let cur = m.get(SWAP_SEQ)?.map_or(0, |v| v.value());
            if next > cur {
                m.insert(SWAP_SEQ, next)?;
            }
            Ok(())
        })
    }

    /// Every table's rows, rendered, for comparing an index with its snapshot.
    #[cfg(test)]
    pub fn dump_tables(&self) -> Result<Vec<(String, Vec<String>)>> {
        macro_rules! dump {
            ($r:ident; $($t:ident),*) => { vec![$( dump_table(&$r, $t)? ),*] };
        }
        let r = self.db.begin_read()?;
        Ok(for_each_table!(dump!(r)))
    }
}

fn exists(dst: &Path) -> ObjectError {
    ObjectError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("snapshot destination {} exists", dst.display()),
    ))
}

fn copy_table<K: Key + 'static, V: Value + 'static>(
    r: &ReadTransaction,
    w: &WriteTransaction,
    def: TableDefinition<K, V>,
) -> Result<()> {
    let src = r.open_table(def)?;
    let mut dst = w.open_table(def)?;
    for item in src.iter()? {
        let (k, v) = item?;
        dst.insert(k.value(), v.value())?;
    }
    Ok(())
}

#[cfg(test)]
fn dump_table<K: Key + 'static, V: Value + 'static>(
    r: &ReadTransaction,
    def: TableDefinition<K, V>,
) -> Result<(String, Vec<String>)>
where
    for<'a> K::SelfType<'a>: std::fmt::Debug,
    for<'a> V::SelfType<'a>: std::fmt::Debug,
{
    let mut rows = Vec::new();
    for item in r.open_table(def)?.iter()? {
        let (k, v) = item?;
        rows.push(format!("{:?} => {:?}", k.value(), v.value()));
    }
    Ok((def.name().to_string(), rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table opened outside [`for_each_table!`] makes the snapshot refuse, never skip it.
    #[test]
    fn snapshot_refuses_a_table_missing_from_the_list() {
        let dir = std::env::temp_dir().join(format!("jkb-ix-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ix = Index::open(&dir.join("ix.redb")).unwrap();
        ix.write(|w| {
            w.open_table(TableDefinition::<&str, u64>::new("unlisted"))?;
            Ok(())
        })
        .unwrap();
        let dst = dir.join("snap.redb");
        assert!(ix.snapshot_to(&dst).is_err());
        assert!(!dst.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "temp copy removed: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
