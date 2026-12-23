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

/// The highest sequence number [`Index::bump_seq_past`] accepts: half the range, so
/// at least 2^63 swaps remain after any bump.
pub(crate) const MAX_SEQ_BUMP: u64 = u64::MAX / 2;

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
        publish(dst, |file| self.copy_into(file))
    }

    fn copy_into(&self, file: File) -> Result<u64> {
        let copy = db_builder().create_file(file)?;
        let r = self.db.begin_read()?;
        check_tables(&r)?;
        let seq = r.open_table(META)?.get(SWAP_SEQ)?.map_or(0, |v| v.value());
        let w = copy.begin_write()?;
        for_each_table!(copy_tables!(r, w));
        w.commit()?;
        Ok(seq)
    }

    /// Raise the swap sequence number to at least `n + 1`, in one transaction. Run after
    /// restoring the index from a backup, with `n` the highest sequence number handed to
    /// [`release_local_after`](Self::release_local_after) (or read by
    /// [`index_seq`](Self::index_seq)) before the restore. A restored index rewinds its number to the
    /// backup's, so the next swap would reuse a number an earlier backup already
    /// covered, and a release with that pre-restore number would free the new swap's
    /// local copy while no off-host index yet names its remote one.
    ///
    /// What the last off-host copy held ([`backup_copy_seq`](Self::backup_copy_seq)) is
    /// forgotten: that was said of the state before, and a restored index, its change number
    /// rewound too, could reach the same number with other files. So its first copy always goes.
    ///
    /// An `n` above [`MAX_SEQ_BUMP`] is refused: no real index comes near it, and one that
    /// close to `u64::MAX` would leave swaps no room to count up and wedge the mover.
    pub fn bump_seq_past(&self, n: u64) -> Result<()> {
        if n > MAX_SEQ_BUMP {
            return Err(ObjectError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("swap sequence {n} leaves no headroom: refusing to bump past it"),
            )));
        }
        let next = n + 1;
        self.write(|w| {
            let mut m = w.open_table(META)?;
            let cur = m.get(SWAP_SEQ)?.map_or(0, |v| v.value());
            if next > cur {
                m.insert(SWAP_SEQ, next)?;
            }
            m.remove(super::backup_copy::COPIED_SEQ)?;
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

/// Build a fresh index at `dst` with `build` and make it durable, never replacing `dst`:
/// an existing path is refused. The file is built as a 0600 temp beside `dst`, fsynced,
/// hard-linked into place (which fails rather than overwrite) and the directory fsynced,
/// so `dst` either is absent or a whole, durable index. `build` gets the open temp file
/// and must have dropped every handle on it when it returns.
pub(super) fn publish<T>(dst: &Path, build: impl FnOnce(File) -> Result<T>) -> Result<T> {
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
    // Created here, never truncating: a path someone else holds is refused and left
    // alone, so everything below may remove `tmp` as ours.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let linked = (|| {
        // `mode` is masked by the umask; make it exactly 0600 whatever the umask.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let v = build(file)?;
        File::open(&tmp)?.sync_all()?;
        std::fs::hard_link(&tmp, dst).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => exists(dst),
            _ => e.into(),
        })?;
        Ok(v)
    })();
    let v = match linked {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    // `dst` is linked: a failed unlink of the temp name only leaves a stray file, and
    // the snapshot itself is still made durable and returned.
    if let Err(e) = std::fs::remove_file(&tmp) {
        tracing::warn!(tmp = %tmp.display(), error = %e, "index snapshot: temp file left behind");
    }
    File::open(&dir)?.sync_all()?;
    Ok(v)
}

/// Refuse a source with a table [`for_each_table!`] doesn't list: a copy would skip it.
pub(super) fn check_tables(r: &ReadTransaction) -> Result<()> {
    let known = for_each_table!(table_names!());
    for t in r.list_tables()? {
        if !known.contains(&t.name()) {
            return Err(ObjectError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "index table {} is missing from for_each_table!: refusing a partial snapshot",
                    t.name()
                ),
            )));
        }
    }
    if let Some(t) = r.list_multimap_tables()?.next() {
        return Err(ObjectError::Io(io::Error::other(format!(
            "index multimap table {} is not copied by snapshots",
            t.name()
        ))));
    }
    Ok(())
}

fn exists(dst: &Path) -> ObjectError {
    ObjectError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("snapshot destination {} exists", dst.display()),
    ))
}

pub(super) fn copy_table<K: Key + 'static, V: Value + 'static>(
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
        let err = ix.snapshot_to(&dst).unwrap_err();
        assert!(
            matches!(&err, ObjectError::Io(e) if e.kind() == io::ErrorKind::InvalidData
                && e.to_string().contains("index table unlisted is missing from for_each_table!")),
            "{err:?}"
        );
        assert!(!dst.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "temp copy removed: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A temp path that already exists is someone else's: refused, and left in place.
    #[test]
    fn snapshot_leaves_a_foreign_temp_file_alone() {
        let dir = std::env::temp_dir().join(format!("jkb-ix-snap-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ix = Index::open(&dir.join("ix.redb")).unwrap();
        let next = TMP_SEQ.load(Ordering::Relaxed);
        let foreign: Vec<_> = (next..next + 64)
            .map(|i| dir.join(format!(".snap.redb.tmp-{}-{i}", std::process::id())))
            .collect();
        for f in &foreign {
            std::fs::write(f, b"not ours").unwrap();
        }
        let err = ix.snapshot_to(&dir.join("snap.redb")).unwrap_err();
        assert!(matches!(&err, ObjectError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists));
        assert!(
            foreign
                .iter()
                .all(|f| std::fs::read(f).unwrap() == b"not ours")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bump never lowers the number and refuses one with no headroom left.
    #[test]
    fn bump_refuses_a_sequence_without_headroom() {
        let dir = std::env::temp_dir().join(format!("jkb-ix-bump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ix = Index::open(&dir.join("ix.redb")).unwrap();
        ix.bump_seq_past(MAX_SEQ_BUMP).unwrap();
        assert_eq!(ix.index_seq().unwrap(), MAX_SEQ_BUMP + 1);
        assert!(ix.bump_seq_past(MAX_SEQ_BUMP + 1).is_err());
        assert!(ix.bump_seq_past(u64::MAX).is_err());
        assert_eq!(ix.index_seq().unwrap(), MAX_SEQ_BUMP + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
