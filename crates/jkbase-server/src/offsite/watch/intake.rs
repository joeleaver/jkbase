//! Reading the keeper's outbox. It belongs to another user, who may put anything there, so:
//!
//! - **A file is opened, then looked at** (P0-RPT-1): never through a link, never waiting on a
//!   pipe, only a regular file, no more than [`MAX_REPORT`] bytes however it grows meanwhile.
//! - **Nothing in it is believed before its signature** ([`KeeperReport::verify`]), its own number
//!   being the one it is filed under, its bucket ours, and its time neither long past nor to come.
//! - **Only what is new is read**: files numbered above the last report taken, the newest
//!   [`MOST`] of them. What a refused one says is read once; one that couldn't be read is tried
//!   again at every look, as the cause may be mended.
//! - **A file may go while we look**: the keeper replaces the report it writes before deleting by
//!   the one after, and clears old ones away. That is no fault ([`Seen::Vanished`]):
//!   what took its place is looked for at once.

use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::report::{KeeperReport, MAX_REPORT, ReportVerifier};
use jkbase_control::store::is_to_come;
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The keeper keeps 14, and while it deletes one more.
const MOST: usize = 15;
/// Names looked at: a directory filled with junk costs no more than this.
const MOST_NAMES: usize = 10_000;
/// A report older than this says nothing that still helps.
pub(super) const TOO_OLD_SECS: u64 = 14 * 24 * 60 * 60;

/// Why a report was refused.
struct Refused {
    why: String,
    fault: Fault,
}

#[derive(Clone, Copy)]
enum Fault {
    /// Its bytes couldn't be had: tried again.
    Unread,
    /// Only its time, this one: the clock here may be the wrong one, so it is weighed again.
    Time(u64),
    /// What it says: never read again.
    Content,
}

/// What came of reading one report.
#[derive(Debug)]
pub(super) enum Seen {
    Taken(Box<KeeperReport>),
    /// Refused, now or before.
    Refused,
    /// It was listed and is no longer there.
    Vanished,
}

/// The outbox, and what in it was refused.
pub(super) struct Outbox {
    dir: PathBuf,
    refused: BTreeMap<u64, Refused>,
    /// Run before a listed file is opened.
    #[cfg(test)]
    pub(super) before_read: Option<Box<dyn FnMut(u64) + Send>>,
}

impl Outbox {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            refused: BTreeMap::new(),
            #[cfg(test)]
            before_read: None,
        }
    }

    /// The numbers of the files above `last`, oldest first.
    pub(super) fn newer(&mut self, last: Option<u64>) -> Result<Vec<u64>> {
        let what = || format!("the keeper's outbox {}", self.dir.display());
        let meta = std::fs::symlink_metadata(&self.dir).with_context(what)?;
        ensure!(meta.is_dir(), "{} is not a directory", what());
        let mut seqs = Vec::new();
        for entry in std::fs::read_dir(&self.dir)
            .with_context(what)?
            .take(MOST_NAMES)
        {
            let name = entry.with_context(what)?.file_name();
            let seq = name.to_str().and_then(number);
            seqs.extend(seq.filter(|s| last.is_none_or(|l| *s > l)));
        }
        seqs.sort_unstable();
        seqs.drain(..seqs.len().saturating_sub(MOST));
        self.refused.retain(|s, _| seqs.contains(s));
        Ok(seqs)
    }

    /// Report `seq`, if it is to be taken at `now`.
    pub(super) fn read(&mut self, seq: u64, key: &ReportVerifier, bucket: &str, now: u64) -> Seen {
        #[cfg(test)]
        if let Some(f) = &mut self.before_read {
            f(seq);
        }
        match self.refused.get(&seq).map(|r| r.fault) {
            Some(Fault::Content) => return Seen::Refused,
            Some(Fault::Time(t)) if timely(t, now).is_err() => return Seen::Refused,
            Some(Fault::Time(_) | Fault::Unread) | None => {}
        }
        let mut fault = Fault::Unread;
        let mut read = || {
            let bytes = bytes(&self.dir.join(file_name(seq)))?;
            fault = Fault::Content;
            let r = KeeperReport::verify(key, &bytes)?;
            ensure!(r.seq == seq, "it is number {}, filed under another", r.seq);
            ensure!(r.bucket == bucket, "it is about another bucket");
            fault = Fault::Time(r.run_unix);
            timely(r.run_unix, now)?;
            anyhow::Ok(r)
        };
        match read() {
            Ok(r) => {
                self.refused.remove(&seq);
                Seen::Taken(Box::new(r))
            }
            Err(e) if matches!(fault, Fault::Unread) && not_there(&e) => {
                self.refused.remove(&seq);
                Seen::Vanished
            }
            Err(e) => {
                let why = format!("{e:#}");
                if self.refused.get(&seq).is_none_or(|r| r.why != why) {
                    tracing::error!(report = seq, error = %why, "off-host backups: a keeper report is refused");
                }
                self.refused.insert(seq, Refused { why, fault });
                Seen::Refused
            }
        }
    }

    /// Each file refused that no later report has replaced, and why.
    pub(super) fn refusals(&self) -> Vec<String> {
        let all = self.refused.iter();
        all.map(|(seq, r)| format!("{}: {}", file_name(*seq), r.why))
            .collect()
    }
}

fn file_name(seq: u64) -> String {
    format!("{seq:020}.report")
}

/// The number `name` files a report under; `None` for a name the keeper doesn't write.
fn number(name: &str) -> Option<u64> {
    let seq = name.strip_suffix(".report")?.parse().ok()?;
    (file_name(seq) == name).then_some(seq)
}

fn not_there(e: &anyhow::Error) -> bool {
    let io = e.downcast_ref::<std::io::Error>();
    io.is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn timely(run_unix: u64, now: u64) -> Result<()> {
    if is_to_come(run_unix, now) {
        bail!("its time, {run_unix}, is still to come");
    }
    if now.saturating_sub(run_unix) > TOO_OLD_SECS {
        bail!("it is of {run_unix}, over 14 days ago");
    }
    Ok(())
}

/// `path`'s bytes (P0-RPT-1).
fn bytes(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("opening it (a link is refused)")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "it is not a regular file");
    ensure!(meta.len() <= MAX_REPORT, "it is too large");
    let mut out = Vec::new();
    file.take(MAX_REPORT + 1).read_to_end(&mut out)?;
    ensure!(out.len() as u64 <= MAX_REPORT, "it is too large");
    Ok(out)
}
