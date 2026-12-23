//! What goes is told first. A run deletes only what an [`Intent`] names, and only once a signed
//! report naming all of it is on disk where the server picks reports up. So whatever happens
//! after (a crash, a full disk, a check that never ends), it has been told, and the next run
//! says what became of it ([`settle`]). The report after a deletion replaces the one before.
//!
//! **A report always fits.** Everything in it is counted or cut to a size of its own, and those
//! sizes together stay below [`MAX_REPORT`], whatever a bucket holds: verdicts and alerts by the
//! items' standing ([`alerts::by_standing`]), with the rest counted; the list of files left out
//! whole; and of deletions, no more in a run than there is room to tell of. Nothing deleted is
//! ever left out: what doesn't fit isn't deleted, until tomorrow.

use crate::alerts;
use crate::config::Setup;
use crate::notes::{Checked, Notes};
use crate::rules::{self, Plan, Verdicts};
use crate::view::{CLOCK_SLACK, DAY, FileVersion, Inventory, Side, label, plain};
use jkbase_backup::names;
use jkbase_backup::report::{
    Alert, CopyName, Deletion, Email, FileIds, KeeperReport, MAX_REPORT, Verdict, Versions,
    clean_why,
};
use jkbase_seal::ObjectId;
use serde::Serialize;
use std::collections::HashSet;

/// What one run may delete: files by number, the rest by the bytes their names take.
const FILES: usize = 1_000_000;
const COPIES: usize = 16 << 20;
const OTHERS: usize = 4 << 20;
/// Bytes of verdicts, and the most files listed.
const VERDICTS: usize = 24 << 20;
const LISTED: usize = 4_500_000;
/// The keeper's own lines, as many as the server remembers: of problems, and of what blocks
/// deletion.
const LINES: usize = 100;

/// A file id in base64, rounded up.
const ID: usize = 22;
/// One run's deletions.
const RUN: usize = FILES * ID + COPIES + OTHERS;
/// Three of them: gone in the last run, gone in this one, and not sure. An alert names at most a
/// record of 200 bytes and a version of 1024, and a line is at most 1500; quoted, both may double.
const MOST: usize =
    3 * RUN + LISTED * ID + VERDICTS + (alerts::MOST + 2 * LINES) * 3200 + (64 << 10);
const _: () = assert!(MOST as u64 <= MAX_REPORT);

/// Something a run may delete, by its place in the inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum What {
    Marker(u32),
    Note(u32),
    Unreadable(u32),
    Copy(u32),
    File(u32),
}

/// The exact version to delete.
pub fn locate(inv: &Inventory, w: What) -> (Side, String, &str) {
    match w {
        What::Marker(i) => {
            let m = &inv.markers[i as usize];
            (m.side, m.key.clone(), &m.version)
        }
        What::Note(i) => {
            let n = &inv.notes[i as usize];
            (Side::Nightly, n.key.clone(), &n.at.version)
        }
        What::Unreadable(i) => {
            let u = &inv.unreadable[i as usize];
            (u.side, u.key.clone(), &u.at.version)
        }
        What::Copy(i) => {
            let c = &inv.copies[i as usize];
            (c.side, c.name.record.clone(), &c.at.version)
        }
        What::File(i) => {
            let f = &inv.files[i as usize];
            (f.side, names::object(&f.id), &f.at.version)
        }
    }
}

/// Versions by name, as they are told.
#[derive(Debug, Clone, Default)]
pub struct Names {
    pub copies: Vec<CopyName>,
    pub files: Vec<ObjectId>,
    pub hourly_files: Vec<ObjectId>,
    pub others: Vec<String>,
}

impl Names {
    pub fn is_empty(&self) -> bool {
        self.count() == [0; 3]
    }

    /// Copies, files, others.
    pub fn count(&self) -> [usize; 3] {
        let files = self.files.len() + self.hourly_files.len();
        [self.copies.len(), files, self.others.len()]
    }

    pub fn join(mut self, more: Self) -> Self {
        self.copies.extend(more.copies);
        self.files.extend(more.files);
        self.hourly_files.extend(more.hourly_files);
        self.others.extend(more.others);
        self
    }

    pub fn add(&mut self, inv: &Inventory, w: What) {
        let (_, key, version) = locate(inv, w);
        match w {
            What::Copy(i) => self.copies.push(inv.copies[i as usize].name.clone()),
            What::File(i) => {
                let f = &inv.files[i as usize];
                match f.side {
                    Side::Nightly => self.files.push(f.id),
                    Side::Hourly => self.hourly_files.push(f.id),
                }
                // Its id alone wouldn't say which version went.
                if shares_name(inv, i as usize) {
                    self.others.push(label(&key, version));
                }
            }
            _ => self.others.push(label(&key, version)),
        }
    }

    pub fn versions(self) -> Versions {
        Versions {
            copies: self.copies,
            files: FileIds::new(self.files),
            hourly_files: FileIds::new(self.hourly_files),
            others: self.others,
        }
    }
}

/// Whether file `i` has another version (they are sorted by name).
fn shares_name(inv: &Inventory, i: usize) -> bool {
    let is = |j: usize| {
        let (a, b) = (inv.files.get(j), &inv.files[i]);
        a.is_some_and(|a| (a.side, a.id) == (b.side, b.id))
    };
    is(i + 1) || (i > 0 && is(i - 1))
}

/// Its length in a report.
fn length(v: &impl Serialize) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len() + 1)
}

fn lengths(all: &[impl Serialize]) -> usize {
    all.iter().map(length).fold(0, usize::saturating_add)
}

/// All a run is going to delete. Only [`Intent::take`] lets anything be deleted.
#[derive(Debug, Default)]
pub struct Intent {
    allowed: HashSet<What>,
    names: Names,
    /// More is due than one run may tell of.
    pub cut: bool,
}

impl Intent {
    /// What is due by the `verdicts` of today and by those of `before`, which a person has had
    /// since yesterday; as far as it fits.
    pub fn of(inv: &mut Inventory, before: &Verdicts, verdicts: &Verdicts, now: u64) -> Self {
        let mut out = Self::default();
        let mut room = (COPIES, FILES, OTHERS);
        let plan = rules::plan(inv, verdicts, now);
        let known: HashSet<u32> = rules::plan(inv, before, now)
            .due_copies
            .into_iter()
            .collect();
        let notes = plan.due_notes.iter().map(|i| What::Note(*i));
        let unreadable = plan.due_unreadable.iter().map(|i| What::Unreadable(*i));
        for w in notes.chain(unreadable) {
            out.allow(inv, w, &mut room);
        }
        let mut copies = Vec::new();
        for i in plan.due_copies.into_iter().filter(|i| known.contains(i)) {
            if out.allow(inv, What::Copy(i), &mut room) {
                copies.push(i);
            }
        }
        // The files that go once those copies have gone.
        for i in &copies {
            inv.copies[*i as usize].gone = true;
        }
        let after = rules::plan(inv, verdicts, now);
        for i in &copies {
            inv.copies[*i as usize].gone = false;
        }
        for i in after.due_files {
            out.allow(inv, What::File(i), &mut room);
        }
        for i in 0..inv.markers.len() {
            out.allow(inv, What::Marker(i as u32), &mut room);
        }
        out
    }

    fn allow(&mut self, inv: &Inventory, w: What, room: &mut (usize, usize, usize)) -> bool {
        let mut one = Names::default();
        one.add(inv, w);
        let copies = lengths(&one.copies);
        let files = one.files.len() + one.hourly_files.len();
        let others = lengths(&one.others);
        if copies > room.0 || files > room.1 || others > room.2 {
            self.cut = true;
            return false;
        }
        *room = (room.0 - copies, room.1 - files, room.2 - others);
        self.names.add(inv, w);
        self.allowed.insert(w)
    }

    pub fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }

    pub fn versions(&self) -> Versions {
        self.names.clone().versions()
    }

    /// Those of `due` that were told and haven't been taken yet, no more than `most`.
    pub fn take(&mut self, due: impl IntoIterator<Item = What>, most: usize) -> Vec<What> {
        let told = due.into_iter().filter(|w| self.allowed.remove(w));
        told.take(most).collect()
    }

    /// Everything in it, in the order it goes.
    pub fn all(&self) -> Vec<What> {
        let mut all: Vec<What> = self.allowed.iter().copied().collect();
        all.sort_unstable();
        all
    }
}

/// What became of the versions the last report wasn't sure of: those no longer listed have gone,
/// and are told by this run. Still not sure, and returned as they were: one the provider listed
/// and wouldn't serve, as it may be on its way out; and all of them if not everything was
/// listed, or without a time `now` to rely on.
pub fn settle(before: Versions, inv: &Inventory, now: Option<u64>) -> (Names, Versions) {
    let whole = inv.nightly_listed && inv.hourly_listed;
    let Some(now) = now.filter(|_| whole && !before.is_empty()) else {
        return (Names::default(), before);
    };
    let copies: HashSet<&CopyName> = inv.copies.iter().map(|c| &c.name).collect();
    // By name also what couldn't be opened today, copy or not.
    let mut others: HashSet<String> = HashSet::new();
    others.extend(inv.unreadable.iter().map(|u| label(&u.key, &u.at.version)));
    others.extend(inv.notes.iter().map(|n| label(&n.key, &n.at.version)));
    let markers = inv.markers.iter().map(|m| label(&m.key, &m.version));
    others.extend(markers);
    if before.others.iter().any(|o| o.starts_with(names::OBJECTS)) {
        let files = inv.files.iter();
        others.extend(files.map(|f| label(&names::object(&f.id), &f.at.version)));
    }
    let unfetched = inv.unfetched.iter();
    let unfetched: HashSet<String> = unfetched.map(|c| label(&c.record, &c.version_id)).collect();
    let (mut gone, mut unsure) = (Names::default(), Versions::default());
    for c in before.copies {
        let name = label(&c.record, &c.version_id);
        if unfetched.contains(&name) {
            unsure.copies.push(c);
        } else if !copies.contains(&c) && !others.contains(&name) {
            gone.copies.push(c);
        }
    }
    for o in before.others {
        if unfetched.contains(&o) {
            unsure.others.push(o);
        } else if !others.contains(&o) {
            gone.others.push(o);
        }
    }
    let mut room = OTHERS.saturating_sub(lengths(&gone.others));
    let mut files = |side: Side, before: FileIds, gone_files: &mut Vec<ObjectId>| {
        let mut unsure = Vec::new();
        for id in before.iter() {
            let there = versions_of(inv, side, &id);
            // Only the id was told. What was due then was old enough, and still is; a version
            // too young for that came since.
            let due = |f: &FileVersion| f.at.uploaded + side.days() * DAY <= now + 2 * CLOCK_SLACK;
            if there.is_empty() {
                gone_files.push(id);
            } else if !there.iter().any(due) {
                let line = format!("{}: an earlier version", names::object(&id));
                match room.checked_sub(length(&line)) {
                    Some(left) => {
                        room = left;
                        gone.others.push(line);
                    }
                    // Told tomorrow.
                    None => unsure.push(id),
                }
            }
        }
        FileIds::new(unsure)
    };
    unsure.files = files(Side::Nightly, before.files, &mut gone.files);
    unsure.hourly_files = files(Side::Hourly, before.hourly_files, &mut gone.hourly_files);
    (gone, unsure)
}

/// Every version listed of one file name.
fn versions_of<'a>(inv: &'a Inventory, side: Side, id: &ObjectId) -> &'a [FileVersion] {
    let key = (side, id.as_bytes());
    let name = |f: &FileVersion| (f.side, *f.id.as_bytes());
    let start = inv.files.partition_point(|f| name(f) < (key.0, *key.1));
    let rest = &inv.files[start..];
    &rest[..rest.partition_point(|f| name(f) == (key.0, *key.1))]
}

/// The notes as a report tells them: a copy once found good that the listing shows to have a
/// fault is bad from `now` on, not from its next check. Without a whole listing or a time to rely
/// on it has no verdict. For telling only: what is kept and deleted goes by the checks.
pub fn as_listed(notes: &Notes, inv: &Inventory, now: Option<u64>) -> Notes {
    let mut out = notes.clone();
    let now = now.filter(|_| inv.nightly_listed);
    for c in inv.copies.iter().filter(|c| c.side == Side::Nightly) {
        let Some(note) = out.copies.get_mut(&c.name) else {
            continue;
        };
        if !note.checked.as_ref().is_some_and(|k| k.good) {
            continue;
        }
        if let Some(why) = inv.fault(c) {
            note.checked = now.map(|unix| Checked {
                good: false,
                unix,
                why: Some(clean_why(&why)),
            });
        }
    }
    out
}

/// What a report says besides what is there and what went.
#[derive(Debug, Clone, Default)]
pub struct Said {
    pub deletion: Option<Deletion>,
    pub alerts: Vec<Alert>,
    /// For a person, what matters most first.
    pub problems: Vec<String>,
    pub email: Option<Email>,
}

/// A report that can be signed, whatever the inventory holds; and all its problems in words,
/// also those there was no room for.
pub fn report(
    s: &Setup,
    (inv, plan, notes): (&Inventory, &Plan, &Notes),
    said: Said,
    gone: Names,
    deleting: Versions,
    (seq, now): (u64, u64),
) -> (KeeperReport, Vec<String>) {
    let mut problems = said.problems;
    let there = |side| inv.files.iter().filter(move |f| f.side == side && !f.gone);
    let left: HashSet<ObjectId> = there(Side::Nightly).map(|f| f.id).collect();
    let hourly: HashSet<ObjectId> = there(Side::Hourly).map(|f| f.id).collect();
    let mut gone = gone.versions();
    gone.files = FileIds::new(gone.files.iter().filter(|id| !left.contains(id)));
    gone.hourly_files = FileIds::new(gone.hourly_files.iter().filter(|id| !hourly.contains(id)));
    let fits = left.len() <= LISTED;
    if !fits {
        problems.push(format!(
            "there are {} files, more than a report can list, so it says of none that it is there",
            left.len()
        ));
    }
    let (verdicts, left_out) = verdicts(inv, plan, notes);
    if left_out > 0 {
        problems.push(format!(
            "{left_out} verdicts are left out of the report, those of the items known the shortest"
        ));
    }
    let mut deletion = said.deletion.unwrap_or(Deletion::Off);
    if let Deletion::Blocked(why) = &mut deletion {
        *why = lines(std::mem::take(why));
    }
    let mut alerts = said.alerts;
    let own = lines(problems.clone()).into_iter();
    alerts.extend(own.map(|message| Alert::Keeper { message }));
    let report = KeeperReport {
        format: KeeperReport::FORMAT,
        seq,
        bucket: s.nightly.bucket().into(),
        run_unix: now,
        deletion,
        verdicts,
        gone: gone.files,
        gone_copies: gone.copies,
        gone_hourly: gone.hourly_files,
        gone_others: gone.others,
        deleting,
        listed: (inv.nightly_listed && fits).then(|| FileIds::new(left)),
        alerts,
        large_deletion: said.email,
    };
    (report, problems)
}

fn lines(mut all: Vec<String>) -> Vec<String> {
    if all.len() > LINES {
        let more = all.len() - (LINES - 1);
        all.truncate(LINES - 1);
        all.push(format!("and {more} more, in the keeper's log"));
    }
    all.iter().map(|l| plain(l)).collect()
}

/// The verdicts on copies still there, and how many didn't fit: first each item's newest good
/// copy, then the others, items known the longest first.
fn verdicts(inv: &Inventory, plan: &Plan, notes: &Notes) -> (Vec<Verdict>, usize) {
    let mut verdicts = Vec::new();
    let (mut room, mut left_out) = (VERDICTS, 0);
    let items = alerts::by_standing(plan, notes);
    let good = items.iter().filter_map(|s| plan.items[s].newest_good);
    let others = items.iter().flat_map(|s| {
        let item = &plan.items[s];
        let copies = item.copies.iter().rev().copied();
        copies.filter(|i| Some(*i) != item.newest_good)
    });
    for i in good.chain(others) {
        let c = &inv.copies[i as usize];
        let checked = notes.copies.get(&c.name).and_then(|n| n.checked.as_ref());
        let Some(checked) = checked.filter(|_| !c.gone) else {
            continue;
        };
        let v = Verdict {
            copy: c.name.clone(),
            good: checked.good,
            checked_unix: checked.unix,
            why: checked.why.clone(),
        };
        let size = length(&v);
        // Nothing smaller after it: which are in must not hang on their lengths.
        if size > room || left_out > 0 {
            left_out += 1;
            continue;
        }
        room -= size;
        verdicts.push(v);
    }
    verdicts.sort_by(|a, b| a.copy.cmp(&b.copy));
    (verdicts, left_out)
}

#[cfg(test)]
#[path = "tell_tests.rs"]
mod tests;
