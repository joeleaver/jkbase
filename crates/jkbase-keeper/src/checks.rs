//! Reading copies back and having them opened, one at a time, within the day's bytes and hours.
//!
//! **Order** is [`crate::line`]'s. None may take more than a quarter of the day's bytes, or one
//! check more than a quarter of its hours, until every other due one had its turn. The first in
//! line may read one file larger than the whole allowance, and has all the time there is:
//! otherwise what needs that never would be checked. A copy that lost files and is whole again
//! makes its item due, and no more ([`crate::losses`]).
//!
//! **Progress is kept.** Each part read back is noted at once, so a project larger than a day's
//! allowance is checked over several days. A verdict is saved before the next check starts.
//!
//! **A verdict is about the copy or it isn't one.** Only bytes that were read and are wrong, a
//! file missing from a whole listing, or the checker's own word make a copy bad. A provider
//! that won't answer, a full disk, or no time left leave it as it was, and are noted with it
//! ([`Notes::unsure`]): a person is told every day until a check of it ends.

use crate::checker::{Checker, CopyFiles, CopyKind, Good, Outcome, Part};
use crate::config::Setup;
use crate::due;
use crate::line::{self, Entry, Owner, Spot, TURNS};
use crate::losses;
use crate::notes::{Checked, Notes, PartLog, Store};
use crate::reread;
use crate::rules;
use crate::scan::ref_id;
use crate::steps::step;
use crate::view::{CopyView, Inventory};
use anyhow::Result;
use futures_util::StreamExt;
use jkbase_backup::report::{Subject, clean_why};
use jkbase_backup::{Error, FileRef, FileRole, ItemKind, record};
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// Bytes read so far.
    read: u64,
}

impl Budget {
    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

/// One item's part of its owner's turn.
struct Turn {
    allowance: u64,
    /// The longest one check may take.
    limit: Duration,
    /// Its next check has the whole day: the first in line, and the control store.
    first: bool,
    /// That one may still exceed its allowance by one file.
    over: bool,
    /// What came to nothing last time waits until all others had their turn.
    calm: bool,
    /// Its last check read parts that needn't be read again.
    progress: bool,
}

/// How an item's part of a turn ended.
enum End {
    /// Nothing more to do for it today.
    Done,
    /// There is more, after others had their turn: the owner's share is used up.
    More,
    /// It didn't fit. `idle`: it came to nothing at all, so its owner keeps the place.
    Aside { idle: bool },
    /// Next is a copy whose last check came to nothing, behind one in whose place it stood.
    Hangs,
}

enum Step {
    /// As [`Outcome::Good`].
    Good(Good),
    Bad(String),
    CouldNotTell(String),
    /// As [`Outcome::TookTooLong`].
    TookTooLong(String),
    /// Out of bytes or time: what was read is kept, the rest is for another turn.
    Later,
}

/// Check what is due. What came of it is in the notes: a verdict, or why there is none, or since
/// when it waits. Returns what a person should hear besides: that a failure here cut it short, as
/// the run must go on to its report.
pub async fn run(
    s: &Setup,
    work: &Path,
    inv: &Inventory,
    notes: &mut Notes,
    store: &Store,
    checker: &dyn Checker,
    now: u64,
) -> Vec<String> {
    let line = line::up(inv, &rules::items(inv, &notes.verdicts()), notes, now);
    let budget = Budget {
        bytes: s.check_bytes,
        until: Instant::now() + Duration::from_secs(s.check_secs),
        read: 0,
    };
    let mut day = Day {
        open: line.iter().flat_map(|e| e.items.iter().copied()).collect(),
        s,
        work,
        inv,
        notes,
        store,
        checker,
        now,
        budget,
    };
    let ran = day.all(line).await;
    let open = day.open;
    notes.waiting.retain(|subject, _| open.contains(subject));
    for subject in open {
        notes.waiting.entry(subject).or_insert(now);
    }
    let ran = ran.and_then(|()| store.save(notes));
    let cut = ran.err().map(|e| format!("checking was cut short: {e:#}"));
    cut.into_iter().collect()
}

struct Day<'a> {
    s: &'a Setup,
    work: &'a Path,
    inv: &'a Inventory,
    notes: &'a mut Notes,
    store: &'a Store,
    checker: &'a dyn Checker,
    now: u64,
    budget: Budget,
    /// Due, and nothing has come of it yet.
    open: HashSet<Subject>,
}

impl Day<'_> {
    async fn all(&mut self, mut line: VecDeque<Entry>) -> Result<()> {
        let mut log = self.store.parts(self.now)?;
        let quarter = Duration::from_secs(self.s.check_secs / 4);
        let mut for_stuck = quarter;
        // The control store's turn at the whole day, and the first owner's.
        let (mut platform, mut head) = (true, true);
        // Places kept, and the item that needs it.
        let mut kept: HashMap<Spot, (u64, Subject)> = HashMap::new();
        for shared in [true, false] {
            let mut aside = Vec::new();
            while let Some(mut e) = line.pop_front() {
                let first = std::mem::take(match e.spot.owner {
                    Owner::Platform => &mut platform,
                    _ => &mut head,
                });
                let no_time = shared && e.spot.stuck && for_stuck.is_zero();
                // Also a verdict that needs no download takes its time, and there may be a million.
                if !first && (no_time || self.budget.left().is_zero()) {
                    aside.extend(e.items.into_iter().map(|i| (e.spot, i)));
                    continue;
                }
                let began = (Instant::now(), self.budget.read);
                let had = line::to_back(self.notes, e.spot);
                let mut whole = first;
                while let Some(subject) = e.items.pop_front() {
                    let mut turn = Turn {
                        allowance: match shared {
                            true => self.s.check_bytes / 4,
                            false => u64::MAX,
                        },
                        limit: match shared {
                            true => quarter,
                            false => Duration::MAX,
                        },
                        first: whole,
                        over: whole,
                        calm: shared && !e.spot.stuck,
                        progress: false,
                    };
                    whole = false;
                    let end = self.item(subject, &mut log, &mut turn, began).await?;
                    if let End::Aside { idle: true } = end {
                        aside.push((e.spot, subject));
                        // Who was first today goes to the back all the same, or the line might
                        // stand still.
                        if let Some(at) = had.filter(|_| !first) {
                            kept.entry(e.spot).or_insert((at, subject));
                        }
                        break;
                    }
                    if kept.get(&e.spot).is_some_and(|k| k.1 == subject) {
                        kept.remove(&e.spot);
                    }
                    match end {
                        End::Done => {}
                        End::More => e.items.push_back(subject),
                        End::Aside { .. } => aside.push((e.spot, subject)),
                        End::Hangs => {
                            let owner = e.spot.owner;
                            aside.push((Spot { owner, stuck: true }, subject));
                        }
                    }
                    if self.used_up(began) {
                        break;
                    }
                }
                // Also through its owner's later turns today.
                if let Some((at, _)) = kept.get(&e.spot) {
                    self.notes.line.insert(e.spot, *at);
                }
                if e.spot.stuck {
                    for_stuck = for_stuck.saturating_sub(began.0.elapsed());
                }
                if !e.items.is_empty() {
                    line.push_back(e);
                }
            }
            line = line::again(aside);
        }
        Ok(())
    }

    /// Whether what was used since is a whole turn.
    fn used_up(&self, (time, read): (Instant, u64)) -> bool {
        let read = self.budget.read - read;
        time.elapsed() * TURNS >= Duration::from_secs(self.s.check_secs)
            || read.saturating_mul(TURNS.into()) >= self.s.check_bytes
    }

    async fn item(
        &mut self,
        subject: Subject,
        log: &mut PartLog,
        turn: &mut Turn,
        began: (Instant, u64),
    ) -> Result<End> {
        let (inv, now) = (self.inv, self.now);
        let was = self.notes.tried.get(&subject).copied();
        // Anything came of it; and the last was no verdict.
        let (mut had, mut unsure) = (false, false);
        // More than one copy while nothing is good, back through the older ones, and after a
        // check that came to nothing.
        loop {
            let items = rules::items(inv, &self.notes.verdicts());
            let item = &items[&subject];
            let Some(i) = losses::next(inv, item, self.notes, now) else {
                return Ok(End::Done);
            };
            // But the second try of the day comes with the first.
            if had && !unsure && self.used_up(began) {
                return Ok(End::More);
            }
            let c = &inv.copies[i as usize];
            let note = self.notes.copies.get(&c.name);
            let hung = note.is_some_and(|n| n.unsure.is_some());
            // Or an older one whole again would hang daily in the turn its newer one is due in.
            if hung && turn.calm && !unsure && (had || subject != Subject::ControlStore) {
                return Ok(End::Hangs);
            }
            let at = crate::view::at(&c.name.record, &c.name.version_id);
            self.notes.tried.insert(subject, now);
            if !self.checker.knows(c.kind) {
                let why = format!("this keeper can't check copies of its kind ({:?})", c.kind);
                self.notes.unsure(&c.name, now, why);
                self.open.remove(&subject);
                return Ok(End::Done);
            }
            let full = due::full(inv, item, self.notes, now);
            let mut before = None;
            let fault = inv.fault(c);
            let opened = fault.is_none();
            let step = match fault {
                Some(why) => {
                    losses::seen(self.notes, &c.name, now, &why);
                    Step::Bad(why)
                }
                None => {
                    // Should it get this run killed, neither it nor its owner is first tomorrow.
                    let returned = losses::is_turn(inv, item, self.notes, now, i);
                    before = Some(self.notes.begin(subject, &c.name, returned, now));
                    self.store.save(self.notes)?;
                    let job = Job {
                        s: self.s,
                        work: self.work,
                        checker: self.checker,
                        c,
                        full,
                    };
                    turn.progress = false;
                    let step = job.run(log, &mut self.budget, turn).await?;
                    turn.first = false;
                    turn.over = false;
                    step
                }
            };
            if let (Some(b), Step::Later) = (before, &step) {
                // One that has read something had its turn; the rest is for the next.
                self.notes.undo(subject, &c.name, b, !turn.progress);
            }
            let too_long = full && matches!(step, Step::TookTooLong(_));
            let (mut newest_may_be_missing, mut whole_store) = (false, false);
            let (good, why) = match step {
                Step::Good(good) => {
                    if let Some(id) = reread::main_id(inv, c) {
                        log.add(id, id)?;
                    }
                    // Of no other kind: a server from before them refuses a report that has one,
                    // and a copy may have taken over the VM that says so.
                    if c.kind == CopyKind::Item(ItemKind::Mail) {
                        newest_may_be_missing = good.newest_may_be_missing;
                        whole_store = good.whole_store;
                    }
                    (true, (!good.what.is_empty()).then(|| clean_why(&good.what)))
                }
                Step::Bad(why) => (false, Some(clean_why(&why))),
                Step::CouldNotTell(why) | Step::TookTooLong(why) => {
                    let why = clean_why(&why);
                    tracing::warn!(copy = %at, why, "couldn't be checked");
                    self.notes.unsure(&c.name, now, why);
                    if too_long {
                        self.notes.too_long(&c.name, now);
                    }
                    self.open.remove(&subject);
                    self.store.save(self.notes)?;
                    (had, unsure) = (true, true);
                    continue;
                }
                Step::Later => {
                    let idle = !had && !turn.progress;
                    if idle {
                        match was {
                            Some(t) => self.notes.tried.insert(subject, t),
                            None => self.notes.tried.remove(&subject),
                        };
                    }
                    return Ok(End::Aside { idle });
                }
            };
            tracing::info!(copy = %at, good, why, "checked");
            let checked = Checked {
                good,
                unix: now,
                why,
                newest_may_be_missing,
                whole_store,
            };
            self.notes.record(subject, &c.name, checked);
            self.open.remove(&subject);
            (had, unsure) = (true, false);
            // What the listing alone shows costs nothing to find again.
            if opened {
                self.store.save(self.notes)?;
            }
        }
    }
}

struct Job<'a> {
    s: &'a Setup,
    work: &'a Path,
    checker: &'a dyn Checker,
    c: &'a CopyView,
    /// [`due::full`].
    full: bool,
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
                // A restore finds a project's files by the lists alone.
                FileRole::Part if r.kind == ItemKind::Files => {
                    return Err(Step::Bad("its record names a loose part".into()));
                }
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
                        Ok(()) => {
                            log.add(ref_id(p), reread::part_id(p))?;
                            turn.progress = true;
                        }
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
        let (s3, work) = (&self.s.nightly, dir.path());
        match r.kind {
            ItemKind::Disk | ItemKind::Mail => {
                jkbase_backup::fetch_disk_image(s3, f, work, &main).await
            }
            _ => jkbase_backup::fetch_file(s3, f, work, &main).await,
        }
        .map_err(judge)?;
        let parts: Vec<Part> = parts
            .iter()
            .map(|p| Part {
                id: p.id,
                facts: p.facts().digest(),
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
        let mut limit = budget.left().min(turn.limit);
        if turn.first {
            // However long the download took: else a copy that needs the whole day never ends.
            limit = budget
                .left()
                .max(Duration::from_secs(self.s.check_secs / 4));
        }
        let files = CopyFiles {
            kind: self.c.kind,
            main,
            parts,
            index_seq,
            full: self.full,
        };
        let began = Instant::now();
        let asked = self.checker.check(files, limit);
        let end: fn(String) -> Step;
        let why = match tokio::time::timeout(limit + GRACE, asked).await {
            Ok(Outcome::Good(good)) => return Err(Step::Good(good)),
            Ok(Outcome::Bad(why)) => return Err(Step::Bad(why)),
            Ok(Outcome::TookTooLong(why)) => {
                end = Step::TookTooLong;
                why
            }
            Ok(Outcome::CouldNotTell(why)) => {
                end = Step::CouldNotTell;
                why
            }
            // Not even the VM's end was told: it isn't what was read that took so long.
            Err(_) => {
                end = Step::CouldNotTell;
                "the check didn't end in time".into()
            }
        };
        // It was the day or its part of it that ended, and not the time a check of this copy may
        // take: that isn't a try. The first in line always has enough. (The checker counts whole seconds.)
        let cut = began.elapsed() + Duration::from_secs(1) >= limit;
        Err(match cut && !turn.first {
            true => Step::Later,
            false => end(why),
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
    b.read = b.read.saturating_add(bytes);
    Ok(())
}

pub(crate) fn free_bytes(dir: &Path) -> std::io::Result<u64> {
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
