//! Whether an index copy is good, for the backup keeper. Runs in a throwaway microVM: the bytes
//! are a tenant's.
//!
//! Holds a copy to what a hand restore does ([`super::check_backup_copy`], the same code), and
//! to two things the restore learns otherwise: redb's own integrity check, and that the parts the
//! index names are among the copy's, at their size.

use super::restore::check_copy;
use super::*;

/// Why a copy isn't called good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFault {
    /// The copy is at fault.
    Bad(String),
    /// A newer server's: this version can't judge it.
    Unknown(String),
}

fn bad(e: impl std::fmt::Display) -> CopyFault {
    CopyFault::Bad(e.to_string())
}

/// Judge the index in `db`, which is rewritten: give it a scratch view. `part` is the opened
/// size of the copy's part with that file id. A damaged database can panic redb.
pub fn judge_backup_copy(
    mut db: Database,
    seq: u64,
    part: impl Fn(&str) -> Option<u64>,
) -> std::result::Result<CheckedCopy, CopyFault> {
    if !db.check_integrity().map_err(bad)? {
        return Err(bad("the database is damaged"));
    }
    let layout = (|| -> Result<Option<u64>> {
        let r = db.begin_read()?;
        Ok(r.open_table(META)?.get("layout")?.map(|v| v.value()))
    })()
    .map_err(bad)?;
    if let Some(v) = layout.filter(|v| *v > LAYOUT) {
        return Err(CopyFault::Unknown(format!(
            "index layout {v} is newer than this checker's {LAYOUT}"
        )));
    }
    let found = check_copy(&db, seq).map_err(bad)?;
    let copy = BackupCopyReader::of(db);
    let mut after: Option<String> = None;
    loop {
        let page = copy.parts(after.as_deref(), 4096).map_err(bad)?;
        let Some(last) = page.last() else { break };
        after = Some(last.segment.clone());
        for p in &page {
            let id = &p.sent.file_id;
            match part(id) {
                None => return Err(bad(format!("it names part {id}, which it lacks"))),
                Some(n) if n != p.sent.data_size => {
                    return Err(bad(format!(
                        "part {id} is {n} bytes, the index says {}",
                        p.sent.data_size
                    )));
                }
                Some(_) => {}
            }
        }
    }
    Ok(found)
}
