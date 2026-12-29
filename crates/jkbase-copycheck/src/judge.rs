//! Reads the question and opens the copy as what it claims to be.

use crate::overlay::{DRIVE_FAILED, Overlay};
use crate::{database, disk, mail};
use anyhow::{Context, Result, ensure};
use jkbase_common::copy_check::{
    Answer, DEV_COPY, DEV_QUESTION, Good, Kind, PART_LEN, Question, part_facts,
};
use std::fs::File;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::Ordering;

/// Redb's page cache: all else is the index's own id sets.
const CACHE_BYTES: usize = 64 << 20;

/// What a check ends in before its end. `anyhow` errors are the machine's.
pub enum Stop {
    Bad(String),
    CouldNotTell(String),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::CouldNotTell(format!("{e:#}"))
    }
}

pub fn answer() -> Answer {
    let judged = question().map_err(Stop::from).and_then(|(q, parts)| {
        let copy = File::open(DEV_COPY).context(DEV_COPY)?;
        match q.kind {
            Kind::Disk => disk::judge(Path::new(DEV_COPY), q.len, Path::new(crate::SCRATCH))?,
            Kind::Mail { every } => {
                let scratch = Path::new(crate::SCRATCH);
                return mail::judge(Path::new(DEV_COPY), q.len, every, scratch);
            }
            Kind::Database => database::judge(copy, q.len, Path::new(crate::SCRATCH))?,
            _ => {
                let top = scratch_file(&Path::new(crate::SCRATCH).join("top"))?;
                judge_redb(&q, &parts, copy, top)?
            }
        }
        Ok(Good::default())
    });
    let failed = DRIVE_FAILED.load(Ordering::Relaxed);
    match judged {
        Ok(what) if !failed => Answer::Good(what),
        Err(Stop::Bad(why)) if !failed => Answer::Bad(why),
        Err(Stop::CouldNotTell(why)) => Answer::CouldNotTell(why),
        _ => Answer::CouldNotTell("a drive of the check VM failed or filled up".into()),
    }
}

fn question() -> Result<(Question, Vec<u8>)> {
    let mut f = File::open(DEV_QUESTION).context(DEV_QUESTION)?;
    let mut head = [0; 512];
    f.read_exact(&mut head)?;
    let q = Question::decode(&head).context("the question isn't one this image knows")?;
    let len = (q.parts as usize)
        .checked_mul(PART_LEN)
        .context("too many parts")?;
    let mut parts = Vec::with_capacity(len);
    f.take(len as u64).read_to_end(&mut parts)?;
    ensure!(parts.len() == len, "the question is cut short");
    Ok((q, parts))
}

fn scratch_file(at: &Path) -> Result<File> {
    let mut o = File::options();
    let o = o.read(true).write(true).create_new(true);
    o.open(at).with_context(|| at.display().to_string())
}

fn judge_redb(q: &Question, parts: &[u8], copy: File, top: File) -> Result<(), Stop> {
    let (seq, len) = (q.index_seq, q.len);
    // redb makes a new database of an empty file.
    if len == 0 {
        return Err(Stop::Bad("it is empty".into()));
    }
    // A damaged database can panic redb.
    let run = AssertUnwindSafe(|| {
        let db = redb::Builder::new()
            .set_cache_size(CACHE_BYTES)
            .create_with_backend(Overlay::new(copy, len, top))
            .map_err(|e| not_opened(&e.to_string()))?;
        match q.kind {
            Kind::Files => {
                use jkbase_objectstore::{CopyFault, judge_backup_copy};
                let seq = seq.ok_or(Stop::Bad("its record has no index sequence".into()))?;
                let listed = |id: &str| part_facts(parts, &file_id(id)?);
                match judge_backup_copy(db, seq, listed) {
                    Ok(_) => Ok(()),
                    Err(CopyFault::Bad(why)) => Err(Stop::Bad(why)),
                    Err(CopyFault::Unknown(why)) => Err(Stop::CouldNotTell(why)),
                }
            }
            _ => {
                use jkbase_control::store::{CopyFault, judge_control_copy};
                match judge_control_copy(db) {
                    Ok(()) => Ok(()),
                    Err(CopyFault::Bad(why)) => Err(Stop::Bad(why)),
                    Err(CopyFault::Unknown(why)) => Err(Stop::CouldNotTell(why)),
                }
            }
        }
    });
    catch_unwind(run).unwrap_or_else(|_| Err(Stop::Bad("reading it as a database panicked".into())))
}

/// Redb names the format of a file it is too old for; there is no error of its own for it.
fn not_opened(said: &str) -> Stop {
    let why = format!("it doesn't open as a database: {said}");
    match said.contains("Expected file format version <=") {
        true => Stop::CouldNotTell(why),
        false => Stop::Bad(why),
    }
}

/// A file id as we write it: 32 lowercase hex digits. Any other spelling could name one twice.
fn file_id(hex: &str) -> Option<[u8; 16]> {
    let ok = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    if hex.len() != 32 || !hex.bytes().all(ok) {
        return None;
    }
    Some(u128::from_str_radix(hex, 16).ok()?.to_be_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_spelling_is_a_file_id() {
        let id = "00ff0000000000000000000000000abc";
        let mut want = [0; 16];
        want[1] = 0xff;
        want[14] = 0x0a;
        want[15] = 0xbc;
        assert_eq!(file_id(id), Some(want));
        for bad in [
            &id[1..],
            &id.to_uppercase(),
            "+0ff0000000000000000000000000abc",
        ] {
            assert_eq!(file_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_later_file_format_is_not_judged() {
        let f = tempfile::NamedTempFile::new().unwrap();
        drop(redb::Database::create(f.path()).unwrap());
        let mut bytes = std::fs::read(f.path()).unwrap();
        // The format's number, first in both commit slots (redb's own, after its header).
        bytes[64] = 9;
        bytes[192] = 9;
        let q = Question {
            kind: Kind::ControlStore,
            len: bytes.len() as u64,
            index_seq: None,
            parts: 0,
        };
        std::fs::write(f.path(), &bytes).unwrap();
        let r = judge_redb(&q, &[], f.reopen().unwrap(), tempfile::tempfile().unwrap());
        match r {
            Err(Stop::CouldNotTell(why)) => assert!(why.contains("format version"), "{why}"),
            Err(Stop::Bad(why)) => panic!("bad: {why}"),
            Ok(()) => panic!("good"),
        }
    }

    /// As a server that was gone back to sends it, to a check VM no newer.
    #[test]
    fn a_control_store_with_a_table_of_a_newer_server_is_not_judged() {
        let f = tempfile::NamedTempFile::new().unwrap();
        drop(jkbase_control::store::Store::open(f.path()).unwrap());
        let db = redb::Database::create(f.path()).unwrap();
        let txn = db.begin_write().unwrap();
        let new = redb::TableDefinition::<&str, &[u8]>::new("from_the_future");
        txn.open_table(new).unwrap();
        txn.commit().unwrap();
        drop(db);
        let q = Question {
            kind: Kind::ControlStore,
            len: f.as_file().metadata().unwrap().len(),
            index_seq: None,
            parts: 0,
        };
        let r = judge_redb(&q, &[], f.reopen().unwrap(), tempfile::tempfile().unwrap());
        match r {
            Err(Stop::CouldNotTell(why)) => assert!(why.contains("from_the_future"), "{why}"),
            Err(Stop::Bad(why)) => panic!("bad: {why}"),
            Ok(()) => panic!("good"),
        }
    }

    #[test]
    fn rubbish_is_bad_and_does_not_panic_out() {
        for bytes in [vec![], vec![0; 4096], vec![0xff; 64 << 10]] {
            let q = Question {
                kind: Kind::ControlStore,
                len: bytes.len() as u64,
                index_seq: None,
                parts: 0,
            };
            let f = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(f.path(), &bytes).unwrap();
            let r = judge_redb(&q, &[], f.reopen().unwrap(), tempfile::tempfile().unwrap());
            assert!(matches!(r, Err(Stop::Bad(_))), "{} bytes", bytes.len());
        }
    }
}
