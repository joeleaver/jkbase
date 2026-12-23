//! Whether an index copy is good, for the backup keeper. Runs in a throwaway microVM: the bytes
//! are a tenant's.
//!
//! Holds a copy to what a hand restore does ([`super::check_backup_copy`], the same code), and
//! to two things the restore learns otherwise: redb's own integrity check, and that the parts the
//! index names are among the copy's, with the same facts in its part lists ([`PartFacts`]).
//!
//! [`PartFacts`]: jkbase_common::copy_check::PartFacts

use super::restore::{NotOurs, check_copy};
use super::*;

/// Why a copy isn't called good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFault {
    /// The copy is at fault.
    Bad(String),
    /// A newer server's: this version can't judge it.
    Unknown(String),
}

/// The restore's refusal: one of something it can read but doesn't know says only that this
/// version is too old for the copy, or that the copy is wrong. It can't be known which.
fn refused(e: ObjectError) -> CopyFault {
    match &e {
        ObjectError::Io(io) if NotOurs::is(io) => {
            CopyFault::Unknown(format!("{e}: perhaps a newer server's"))
        }
        _ => bad(e),
    }
}

fn bad(e: impl std::fmt::Display) -> CopyFault {
    CopyFault::Bad(e.to_string())
}

/// Judge the index in `db`, which is rewritten: give it a scratch view. `part` is the
/// digest of what the copy's part lists say of the part with that file id. A damaged database can
/// panic redb.
pub fn judge_backup_copy(
    mut db: Database,
    seq: u64,
    part: impl Fn(&str) -> Option<[u8; 32]>,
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
    let found = check_copy(&db, seq).map_err(refused)?;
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
                Some(listed) if listed != p.sent.facts().digest() => {
                    return Err(bad(format!(
                        "its index and its part lists disagree on part {id}"
                    )));
                }
                Some(_) => {}
            }
        }
    }
    Ok(found)
}
