//! The mail store's log, read before the mail server opens it.
//!
//! The server drops the log from where it stops making sense and says nothing of it, whether that
//! is a write a power cut tore or damage that takes every later letter along. So it is judged here
//! first. The copy is of a disk as after a power cut, with no help from the guest: what wasn't
//! synced yet may be there, torn, zeros, older bytes, or whole after a gap.
//!
//! **What the engine does** (rhypedb-storage's `lsm/commit.rs`, `wal.rs`, `lsm.rs`, `lsm/flush.rs`):
//! - Commits go out in groups. A group is one write at the log's end, then an fsync, and only then
//!   comes the next. Two or more commits share one up to 1 MiB; a larger group is one commit.
//!   So **all that can be in flight is one group, and all before it is synced.**
//! - A write that failed is cut off, or the log replaced, before anything follows it.
//! - The manifest is durable before the log is made; the log's head before its first commit. A
//!   flush puts a new log, synced, in the old one's place by a rename. The first table comes from
//!   a flush.
//!
//! **What follows**, with E where the last commit ends that replay reaches:
//! - Nothing after E: whole.
//! - A whole commit that starts after E and ends over a group's size past it: its group began
//!   after E, so what lies between was synced, and is broken. Bad.
//! - No more after E than one group can be, and no whole footer in it: what a power
//!   cut leaves of the group in flight, of which nobody was told. Replay drops just what is after
//!   E. Good, and said so.
//!   **What that promises:** all before E is there, and no more. A log that lost its end in the
//!   middle of a write looks the same, however much synced mail was behind it: nothing in the
//!   store says how far its log must reach. So the newest changes may be missing, amount unknown.
//! - A whole footer behind the break: what came later landed, what came before it didn't. A power
//!   cut can do that within a group, and damage to one of the last synced ones looks no different,
//!   but would cost letters somebody was told of: not told.
//! - More after E than several commits are written in, and no proof as above: one large commit in
//!   flight, or damage with a torn end behind it. A large value may hold what looks like commits,
//!   so even whole ones prove nothing unless they run on to the end: not told.
//! - No log, or one without its head, is damage once there is a table; before, it may be a store
//!   being made. No manifest beside a log with its head is damage.
//!
//! **What no copy shows:** a log that ends at the end of a commit, with synced ones gone behind it.

use crate::judge::Stop;

/// As rhypedb-storage writes it (its `wal.rs`): a name, the format's number, then records.
const NAME: &[u8] = b"RHYPWAL";
const FORMAT: u8 = 1;
const START: usize = NAME.len() + 1;
/// CRC-32 of all that follows, version, type, the lengths of key and value; then those two.
const HEAD: usize = 21;
const COMMIT: u8 = 3;
/// The types there are: 1 to this.
const LAST_TYPE: u8 = 4;
/// A commit's last record from its type on: no key, and 8 bytes of value.
const FOOTER: [u8; 9] = [COMMIT, 0, 0, 0, 0, 0, 0, 0, 8];
/// More than several commits are ever written in at once: twice the engine's limit, which it
/// counts only about.
const GROUP: usize = 2 << 20;
/// What may be summed in the search for whole commits after a break. Only bytes made for it
/// need more.
const MOST_SUMMED: u64 = 4 << 30;

/// What else there is of the store.
#[derive(Clone, Copy)]
pub struct Files {
    pub manifest: bool,
    /// Any table.
    pub table: bool,
}

#[derive(Debug, PartialEq)]
pub enum Log {
    Whole,
    /// So many bytes at its end make no sense, and replay drops them. What was behind them, if the
    /// log was cut, nothing tells.
    Cut(usize),
}

struct Record {
    version: u64,
    kind: u8,
    len: usize,
    /// What a commit says it has before it.
    count: Option<u64>,
}

/// How long the record at the start of `b` says it is, if that fits.
fn length(b: &[u8]) -> Option<usize> {
    let word = |at: usize| u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes")) as usize;
    let len = (b.len() >= HEAD).then(|| HEAD + word(13) + word(17))?;
    (len <= b.len()).then_some(len)
}

fn record(b: &[u8], summed: &mut u64) -> Option<Record> {
    let len = length(b)?;
    *summed += len as u64;
    if crc32fast::hash(&b[4..len]).to_be_bytes() != b[..4] {
        return None;
    }
    let value = &b[len - u32::from_be_bytes(b[17..21].try_into().expect("4 bytes")) as usize..len];
    Some(Record {
        version: u64::from_be_bytes(b[4..12].try_into().expect("8 bytes")),
        kind: b[12],
        len,
        count: value.try_into().ok().map(u64::from_be_bytes),
    })
}

/// Whole commits in a row.
struct Run {
    /// Where the last one ends.
    end: usize,
    /// The last one's version; 0 if there is none.
    version: u64,
    /// It stopped at a whole record of a type not known here.
    unknown: bool,
}

/// The commits from `at` on, as replay takes them.
fn run(log: &[u8], mut at: usize, summed: &mut u64) -> Run {
    let mut run = Run {
        end: at,
        version: 0,
        unknown: false,
    };
    let mut pending = 0;
    while let Some(r) = record(&log[at..], summed) {
        at += r.len;
        match r.kind {
            COMMIT if r.count != Some(pending) => break,
            COMMIT => {
                pending = 0;
                run.end = at;
                run.version = r.version;
            }
            1..=LAST_TYPE => pending += 1,
            _ => {
                run.unknown = true;
                break;
            }
        }
    }
    run
}

/// Whether what was synced of it is still there.
pub fn judge(log: Option<&[u8]>, files: Files) -> Result<Log, Stop> {
    judge_within(log, files, MOST_SUMMED)
}

fn judge_within(log: Option<&[u8]>, files: Files, most: u64) -> Result<Log, Stop> {
    let bad = |why: &str| Err(Stop::Bad(why.into()));
    let unsure = |why: &str| Err(Stop::CouldNotTell(why.into()));
    let log = log.unwrap_or_default();
    match log.strip_prefix(NAME) {
        Some([FORMAT, ..]) => {}
        Some([_, ..]) => return unsure("its log is of a format this image doesn't know"),
        _ if files.table => return bad("its store has lost its log, or the log's head"),
        // Its head is synced before anything follows it.
        _ if log.len() > START => return bad("its log is damaged at its head"),
        _ => return unsure("it holds no mail store, or one that was just being made"),
    }
    if !files.manifest {
        return bad("its store has lost the list of its tables");
    }
    let mut summed = 0;
    let whole = run(log, START, &mut summed);
    if whole.unknown {
        return unsure("its log has a record this image doesn't know");
    }
    if whole.end == log.len() {
        return Ok(Log::Whole);
    }
    let tail = log.len() - whole.end;
    // A commit's start is known where it follows another's end. Bytes that only look like one,
    // within a letter, aren't followed by commits up to the log's end; a log written before this
    // one, by blocks of it that show through, has lower versions.
    let mut from = whole.end;
    while let Some(at) = log[from..].windows(FOOTER.len()).position(|w| w == FOOTER) {
        let kind = from + at;
        from = kind + 1;
        let start = kind - 12;
        if start < whole.end {
            continue;
        }
        let Some(footer) = record(&log[start..], &mut summed) else {
            continue;
        };
        if footer.version > whole.version {
            if tail <= GROUP {
                return unsure("its log has a gap near its end: a power cut's, or damage");
            }
            let after = run(log, start + footer.len, &mut summed);
            if after.unknown {
                return unsure("its log has a record this image doesn't know");
            }
            if after.version > footer.version && after.end == log.len() {
                return bad("its log is damaged: the mail server would drop letters after it");
            }
        }
        if summed > most {
            return unsure("its log ends in something that takes too long to read");
        }
    }
    match tail <= GROUP {
        true => Ok(Log::Cut(tail)),
        false => unsure("its log ends in a long torn write: a power cut's, or damage"),
    }
}

#[cfg(test)]
#[path = "mail_log_tests.rs"]
pub mod tests;
