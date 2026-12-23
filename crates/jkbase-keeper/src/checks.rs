//! Reading copies back and having them opened, one at a time, within the day's bytes and hours.
//!
//! **Order.** The item longest without a try goes first, and none may take more than a quarter
//! of the day's bytes until every other due one had its turn, so one huge project can't keep
//! the rest from being checked. What is left over then goes to those cut short. The first in
//! line may read one file larger than the whole allowance: otherwise it never would be. A copy
//! that lost files and is whole again makes its item due, and no more ([`crate::losses`]).
//!
//! **Progress is kept.** Each part read back is noted at once, so a project larger than a day's
//! allowance is checked over several days. A verdict is saved before the next check starts.
//!
//! **A verdict is about the copy or it isn't one.** Only bytes that were read and are wrong, a
//! file missing from a whole listing, or the checker's own word make a copy bad. A provider
//! that won't answer, a full disk, or no time left leave it as it was.

use crate::checker::{Checker, CopyFiles, CopyKind, Outcome, Part};
use crate::config::Setup;
use crate::due::Depth;
use crate::losses;
use crate::notes::{Checked, Notes, PartLog, Store};
use crate::rules;
use crate::scan::ref_id;
use crate::steps::step;
use crate::view::{CopyView, Inventory};
use anyhow::Result;
use futures_util::StreamExt;
use jkbase_backup::report::{Subject, clean_why};
use jkbase_backup::{Error, FileRef, FileRole, record};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

/// Parts up to this size are read [`PARTS`] at a time: a million small ones, each a request of
/// a tenth of a second, would take a day one by one.
const SMALL_PART: u64 = 8 << 20;
const PARTS: usize = 8;
/// The control store carries no size of its own; no honest one is near this.
const MAX_CONTROL: u64 = 16 << 30;
/// Parts one copy may name: about 1.2 GiB of entries, where the unit allows 2 GiB in all, and
/// several times the files there are. More would get every run killed, before any report.
const MAX_PARTS: usize = 3_000_000;
/// Beyond its limit, how long a checker may take to say so.
const GRACE: Duration = Duration::from_secs(300);

/// What is left of the day.
struct Budget {
    bytes: u64,
    until: Instant,
}

impl Budget {
    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

/// One item's turn.
struct Turn {
    allowance: u64,
    /// The first in line today.
    first: bool,
    /// It may still exceed its allowance by one file.
    over: bool,
}

enum Step {
    Good,
    Bad(String),
    CouldNotTell(String),
    /// Out of bytes or time: what was read is kept, the rest is for another turn.
    Later,
    /// [`Depth::Parts`]: read back, and nothing said about the copy.
    Read,
}

/// Check what is due. Returns what a person should hear, besides the verdicts; that a failure
/// here cut it short is part of that, as the run must go on to its report.
pub async fn run(
    s: &Setup,
    work: &Path,
    inv: &Inventory,
    notes: &mut Notes,
    store: &Store,
    checker: &dyn Checker,
    now: u64,
) -> Vec<String> {
    let mut heard = Vec::new();
    let ran = check_all(s, work, inv, notes, store, checker, now, &mut heard).await;
    let mut out = rules::shorten(heard, "copies couldn't be checked");
    if let Err(e) = ran {
        out.insert(0, format!("checking was cut short: {e:#}"));
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn check_all(
    s: &Setup,
    work: &Path,
    inv: &Inventory,
    notes: &mut Notes,
    store: &Store,
    checker: &dyn Checker,
    now: u64,
    heard: &mut Vec<String>,
) -> Result<()> {
    let mut parts = store.parts(now)?;
    let mut budget = Budget {
        bytes: s.check_bytes,
        until: Instant::now() + Duration::from_secs(s.check_secs),
    };
    let mut line: Vec<Subject> = {
        let items = rules::items(inv, &notes.verdicts());
        let due = items
            .iter()
            .filter(|(_, item)| losses::next(inv, item, notes, now).is_some());
        due.map(|(s, _)| *s).collect()
    };
    line.sort_by_key(|s| (notes.tried.get(s).copied().unwrap_or(0), *s));
    for pass in 0..2 {
        let mut again = Vec::new();
        for (n, subject) in line.into_iter().enumerate() {
            let first = pass == 0 && n == 0;
            // Also a verdict that needs no download takes its time, and there may be a million.
            if !first && budget.left().is_zero() {
                again.push(subject);
                continue;
            }
            let mut turn = Turn {
                allowance: match pass {
                    0 => s.check_bytes / 4,
                    _ => u64::MAX,
                },
                first,
                over: first,
            };
            // More than one copy only while nothing is good: then back through the older ones.
            loop {
                let items = rules::items(inv, &notes.verdicts());
                let item = &items[&subject];
                let Some((i, depth)) = losses::next(inv, item, notes, now) else {
                    break;
                };
                let c = &inv.copies[i as usize];
                let at = crate::view::at(&c.name.record, &c.name.version_id);
                let job = Job {
                    s,
                    work,
                    checker,
                    c,
                    depth,
                };
                let went = notes.tried.insert(subject, now) == Some(now);
                if !checker.knows(c.kind) {
                    heard.push(format!(
                        "{at} couldn't be checked: this keeper can't check copies of its kind ({:?})",
                        c.kind
                    ));
                    break;
                }
                let fault = inv.fault(c);
                let opened = fault.is_none();
                let mut before = None;
                let step = match fault {
                    Some(why) => {
                        losses::seen(notes, &c.name, now, &why);
                        Step::Bad(why)
                    }
                    None => {
                        // Should it get this run killed, it isn't first in line again tomorrow.
                        before = losses::tried(notes, &c.name, Some(now));
                        store.save(notes)?;
                        job.run(&mut parts, &mut budget, &mut turn).await?
                    }
                };
                let (good, why) = match step {
                    Step::Good => (true, None),
                    Step::Bad(why) => (false, Some(clean_why(&why))),
                    Step::CouldNotTell(why) => {
                        heard.push(format!("{at} couldn't be checked: {}", clean_why(&why)));
                        break;
                    }
                    Step::Later => {
                        // What others of the item left no room for has still to wait its turn.
                        if went {
                            losses::tried(notes, &c.name, before);
                        }
                        again.push(subject);
                        break;
                    }
                    Step::Read => break,
                };
                tracing::info!(copy = %at, good, why, "checked");
                let unix = now;
                notes.record(subject, &c.name, Checked { good, unix, why });
                // What the listing alone shows costs nothing to find again.
                if opened {
                    store.save(notes)?;
                }
            }
        }
        line = again;
    }
    if !line.is_empty() {
        tracing::info!(items = line.len(), "checks left for another day");
    }
    store.save(notes)
}

struct Job<'a> {
    s: &'a Setup,
    work: &'a Path,
    checker: &'a dyn Checker,
    c: &'a CopyView,
    depth: Depth,
}

/// `Err` is the step to end on.
type Go<T> = std::result::Result<T, Step>;

fn judge(e: Error) -> Step {
    match e.is_copy_fault() {
        true => Step::Bad(e.to_string()),
        false => Step::CouldNotTell(e.to_string()),
    }
}

impl Job<'_> {
    async fn run(&self, log: &mut PartLog, budget: &mut Budget, turn: &mut Turn) -> Result<Step> {
        let done = match self.c.kind {
            CopyKind::ControlStore => self.control_store(budget, turn).await,
            CopyKind::Item(_) => self.item(log, budget, turn).await?,
        };
        Ok(done.unwrap_or_else(|step| step))
    }

    async fn control_store(&self, budget: &mut Budget, turn: &mut Turn) -> Go<Step> {
        let at = &self.c.at;
        spend(budget, turn, at.size)?;
        let cap = MAX_CONTROL.min(self.free()?.saturating_sub(at.size) / 2);
        let dir = self.scratch()?;
        let main = dir.path().join("main");
        let identity = jkbase_seal::Identity::from_file_text(&self.s.identity.to_secret_string())
            .map_err(|e| Step::CouldNotTell(e.to_string()))?;
        let fetched = jkbase_backup::fetch_control_store(
            &self.s.nightly,
            &at.version,
            at.size,
            cap,
            identity,
            dir.path(),
            &main,
        );
        match fetched.await {
            Ok(()) => {}
            // It may only have outgrown the room there is.
            Err(e) if cap < MAX_CONTROL => return Err(Step::CouldNotTell(e.to_string())),
            Err(e) => return Err(judge(e)),
        }
        self.open(&main, &[], None, budget, turn).await
    }

    async fn item(
        &self,
        log: &mut PartLog,
        budget: &mut Budget,
        turn: &mut Turn,
    ) -> Result<Go<Step>> {
        let (r, parts) = match self.names().await {
            Ok(named) => named,
            Err(step) => return Ok(Err(step)),
        };
        if let Err(step) = self.read_back(&parts, log, budget, turn).await? {
            return Ok(Err(step));
        }
        if self.depth == Depth::Parts {
            return Ok(Ok(Step::Read));
        }
        Ok(self.main(&r, parts, budget, turn).await)
    }

    /// The record, read again for its keys, and every part it names, lists expanded.
    async fn names(&self) -> Go<(record::CopyRecord, Vec<FileRef>)> {
        let s3 = &self.s.nightly;
        let name = &self.c.name;
        let sealed = jkbase_backup::fetch_envelope(s3, &name.record, &name.version_id)
            .await
            .map_err(judge)?;
        let r = record::open_record(&self.s.identity, &sealed).map_err(judge)?;
        let mut parts = Vec::new();
        for f in &r.files {
            match f.role {
                FileRole::Main => {}
                FileRole::Part => parts.push(f.clone()),
                FileRole::PartList => parts.extend(
                    jkbase_backup::fetch_part_list(s3, f, self.work)
                        .await
                        .map_err(judge)?,
                ),
            }
            if parts.len() > MAX_PARTS {
                let why = "it names more files than this keeper has memory to check: it stays \
                           unchecked until a keeper with a higher MAX_PARTS runs (docs/keeper.md)";
                return Err(Step::CouldNotTell(why.into()));
            }
        }
        let own = r.files.iter().filter(|f| f.role != FileRole::Part);
        let mut seen: HashSet<_> = own.map(|f| f.id).collect();
        if !parts.iter().all(|p| seen.insert(p.id)) {
            return Err(Step::Bad("a file is named twice".into()));
        }
        parts.sort_unstable_by_key(|p| p.id);
        Ok((r, parts))
    }

    /// Read back every part not read within the year.
    async fn read_back(
        &self,
        parts: &[FileRef],
        log: &mut PartLog,
        budget: &mut Budget,
        turn: &mut Turn,
    ) -> Result<Go<()>> {
        let stale: Vec<&FileRef> = parts.iter().filter(|p| !log.is_fresh(&ref_id(p))).collect();
        let (small, big): (Vec<&FileRef>, Vec<&FileRef>) =
            stale.into_iter().partition(|p| p.sealed_size <= SMALL_PART);
        for (group, at_once) in [(small, PARTS), (big, 1)] {
            for batch in group.chunks(at_once) {
                // As many as the allowance covers: the rest of a batch that doesn't fit waits.
                let mut out = None;
                let mut fits = Vec::new();
                for p in batch {
                    match spend(budget, turn, p.sealed_size).and_then(|()| self.room(p.sealed_size))
                    {
                        Ok(()) => fits.push(*p),
                        Err(step) => {
                            out = Some(step);
                            break;
                        }
                    }
                }
                let read = futures_util::stream::iter(fits)
                    .map(|p| async move {
                        let r = jkbase_backup::verify_file(&self.s.nightly, p, self.work).await;
                        (p, r)
                    })
                    .buffer_unordered(at_once)
                    .collect::<Vec<_>>()
                    .await;
                for (p, r) in read {
                    match r {
                        Ok(()) => log.add(ref_id(p))?,
                        // A fault outranks running out: it is what a person must hear.
                        Err(e) => {
                            let step = judge(e);
                            if out.is_none() || matches!(step, Step::Bad(_)) {
                                out = Some(step);
                            }
                        }
                    }
                }
                if let Some(step) = out {
                    return Ok(Err(step));
                }
            }
        }
        Ok(Ok(()))
    }

    async fn main(
        &self,
        r: &record::CopyRecord,
        parts: Vec<FileRef>,
        budget: &mut Budget,
        turn: &mut Turn,
    ) -> Go<Step> {
        let Some(f) = r.main() else {
            return Err(Step::Bad("it has no main file".into()));
        };
        spend(budget, turn, f.sealed_size)?;
        self.room(f.sealed_size.saturating_add(f.data_size))?;
        let dir = self.scratch()?;
        let main = dir.path().join("main");
        jkbase_backup::fetch_file(&self.s.nightly, f, dir.path(), &main)
            .await
            .map_err(judge)?;
        let parts: Vec<Part> = parts
            .iter()
            .map(|p| Part {
                id: p.id,
                data_size: p.data_size,
            })
            .collect();
        self.open(&main, &parts, r.index_seq, budget, turn).await
    }

    async fn open(
        &self,
        main: &Path,
        parts: &[Part],
        index_seq: Option<u64>,
        budget: &Budget,
        turn: &Turn,
    ) -> Go<Step> {
        let mut limit = budget.left();
        if turn.first {
            // However long the download took: else a copy that needs the whole day never ends.
            limit = limit.max(Duration::from_secs(self.s.check_secs / 4));
        }
        let files = CopyFiles {
            kind: self.c.kind,
            main,
            parts,
            index_seq,
        };
        let asked = self.checker.check(files, limit);
        Err(match tokio::time::timeout(limit + GRACE, asked).await {
            Ok(Outcome::Good) => Step::Good,
            Ok(Outcome::Bad(why)) => Step::Bad(why),
            Ok(Outcome::CouldNotTell(why)) => Step::CouldNotTell(why),
            Err(_) => Step::CouldNotTell("the check didn't end in time".into()),
        })
    }

    fn scratch(&self) -> Go<tempfile::TempDir> {
        step("make room for a copy")
            .and_then(|()| tempfile::TempDir::new_in(self.work))
            .map_err(|e| Step::CouldNotTell(e.to_string()))
    }

    /// Bytes the state directory's disk can spare: customers' data may be on the same one.
    fn free(&self) -> Go<u64> {
        let free = free_bytes(self.work).map_err(|e| Step::CouldNotTell(e.to_string()))?;
        Ok(free.saturating_sub(self.s.keep_free))
    }

    fn room(&self, need: u64) -> Go<()> {
        match self.free()? >= need {
            true => Ok(()),
            false => Err(Step::CouldNotTell(format!(
                "there is no room on disk for {need} bytes"
            ))),
        }
    }
}

fn spend(b: &mut Budget, t: &mut Turn, bytes: u64) -> Go<()> {
    let fits = bytes <= t.allowance.min(b.bytes) && !b.left().is_zero();
    if !fits && !std::mem::take(&mut t.over) {
        return Err(Step::Later);
    }
    t.allowance = t.allowance.saturating_sub(bytes);
    b.bytes = b.bytes.saturating_sub(bytes);
    Ok(())
}

fn free_bytes(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: an all-zero statvfs is a valid value; the path is NUL-terminated and both outlive
    // the call, which writes only the struct.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}
