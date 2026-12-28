//! The keeper's own notes: what passed and when. Three files in the state directory:
//!
//! - `notes`: verdicts, tries, the report counter, growth. Rewritten whole, atomically, after
//!   every check, with a checksum: a torn or edited file reads as *lost*, never as other facts.
//! - `parts`: which parts and main files were read back and when, appended to as they are, so a
//!   check cut short doesn't start over; and which of them were gone since ([`crate::reread`]).
//!   Losing it means reading all parts again.
//! - `baseline`: what the newest good copies held yesterday ([`crate::growth`]). Losing it costs
//!   one day's comparison.
//!
//! **Lost notes** (a first run is the same thing): [`Notes::rebuilding`] is set, and nothing is
//! deleted until every item has been checked again. A file that is there but can't be trusted is
//! kept aside for a person, not overwritten.

use crate::growth::{Baseline, Growth};
use crate::line::Spot;
use crate::rules::{Known, Looks, Verdicts};
use crate::steps::step;
use crate::view::{DAY, Inventory, ListState};
use anyhow::{Context, Result};
use jkbase_backup::report::{CopyName, Subject};
use jkbase_seal::ObjectId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const FORMAT: u32 = 1;

/// The last check of one copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checked {
    pub good: bool,
    pub unix: u64,
    /// Of a good one: what was looked at, where that isn't everything.
    pub why: Option<String>,
    /// As [`jkbase_backup::report::Verdict`] has it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_may_be_missing: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_store: bool,
}

/// Checks of a copy that came to nothing, with none since that came to a verdict. Noted before each
/// begins ([`Notes::begin`]), as one that gets the run killed has no other way to be known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unsure {
    pub since: u64,
    pub last: u64,
    /// Why the last did.
    pub why: String,
    /// The last run in which reading everything took longer than a check may ([`crate::due::full`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub too_long: Option<u64>,
}

/// A copy a listing showed without something it needs ([`crate::losses`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lost {
    /// The last run that saw it so: what the server was told, and when.
    pub seen: u64,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyNote {
    pub checked: Option<Checked>,
    pub ever_good: bool,
    /// Its lock as this program last saw or set it: until then nobody can have deleted it, so
    /// a listing without it isn't the bucket's.
    pub locked_until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsure: Option<Unsure>,
    /// Until a later check ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost: Option<Lost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notes {
    format: u32,
    /// The last report's number.
    pub seq: u64,
    pub last_run: u64,
    pub rebuilding: bool,
    /// Every copy last listed in the nightly bucket.
    #[serde(with = "as_list")]
    pub copies: HashMap<CopyName, CopyNote>,
    /// When each item was last tried, whatever came of it: of an owner's, the longest untried
    /// goes first.
    #[serde(with = "as_list")]
    pub tried: HashMap<Subject, u64>,
    /// The line for checks ([`crate::line`]), the lowest place first, and the last one given.
    #[serde(with = "as_list", default)]
    pub line: HashMap<Spot, u64>,
    #[serde(default)]
    pub places: u64,
    /// Items whose check was due and not done, and the first run that didn't get to it.
    #[serde(with = "as_list", default)]
    pub waiting: HashMap<Subject, u64>,
    /// When one of each item's copies that are whole again last had a turn ([`crate::losses`]).
    #[serde(with = "as_list", default)]
    pub returned: HashMap<Subject, u64>,
    pub growth: Growth,
    /// Copies in either bucket that name a damaged part list, and how often that was seen.
    #[serde(with = "as_list", default)]
    pub unread: HashMap<CopyName, Looks>,
    /// When a copy of each item was first called good ([`crate::alerts::by_standing`]).
    #[serde(with = "as_list", default)]
    pub since: HashMap<Subject, u64>,
}

/// Maps whose keys aren't strings, as sorted lists of pairs.
mod as_list {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::{collections::HashMap, hash::Hash};
    pub fn serialize<K: Serialize + Ord, V: Serialize, S: Serializer>(
        m: &HashMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut v: Vec<_> = m.iter().collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        s.collect_seq(v)
    }
    pub fn deserialize<'de, K, V, D>(d: D) -> Result<HashMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

impl Notes {
    /// Notes that know nothing.
    pub fn lost() -> Self {
        Self {
            format: FORMAT,
            seq: 0,
            last_run: 0,
            rebuilding: true,
            copies: HashMap::new(),
            tried: HashMap::new(),
            line: HashMap::new(),
            places: 0,
            waiting: HashMap::new(),
            returned: HashMap::new(),
            growth: Growth::default(),
            unread: HashMap::new(),
            since: HashMap::new(),
        }
    }

    pub fn verdicts(&self) -> Verdicts {
        let known = |n: &CopyNote| Known {
            good: n.checked.as_ref().map(|c| c.good),
            ever_good: n.ever_good,
            unsure: n.unsure.is_some(),
            lost: n.lost.is_some(),
            unread: None,
        };
        let copies = self.copies.iter();
        let mut all: Verdicts = copies.map(|(k, n)| (k.clone(), known(n))).collect();
        for (k, looks) in &self.unread {
            all.entry(k.clone()).or_default().unread = Some(*looks);
        }
        all
    }

    pub fn record(&mut self, subject: Subject, copy: &CopyName, checked: Checked) {
        if checked.good {
            self.since.entry(subject).or_insert(checked.unix);
        }
        let n = self.copies.entry(copy.clone()).or_default();
        n.ever_good |= checked.good;
        n.lost.take_if(|l| l.seen < checked.unix);
        n.checked = Some(checked);
        n.unsure = None;
    }

    /// A check of `copy` ended without a verdict. The one it had, if any, stands.
    pub fn unsure(&mut self, copy: &CopyName, now: u64, why: String) {
        let n = self.copies.entry(copy.clone()).or_default();
        let since = n.unsure.as_ref().map_or(now, |u| u.since);
        let too_long = n.unsure.as_ref().and_then(|u| u.too_long);
        n.unsure = Some(Unsure {
            since,
            last: now,
            why,
            too_long,
        });
    }

    /// What came to nothing just now was a check that read everything, for want of time.
    pub fn too_long(&mut self, copy: &CopyName, now: u64) {
        let n = self.copies.get_mut(copy);
        if let Some(u) = n.and_then(|n| n.unsure.as_mut()) {
            u.too_long = Some(now);
        }
    }

    /// A check of `copy` begins: it came to nothing, until it ends otherwise. `returned`: it is
    /// its item's turn for one that is whole again.
    pub fn begin(&mut self, subject: Subject, copy: &CopyName, returned: bool, now: u64) -> Before {
        let note = self.copies.get(copy);
        let before = Before {
            unsure: note.and_then(|n| n.unsure.clone()),
            returned: returned.then(|| self.returned.insert(subject, now)),
        };
        self.unsure(copy, now, "the keeper was stopped while checking it".into());
        before
    }

    /// The check [`begin`](Self::begin) noted was no try of the copy; and with `turn`, no turn.
    pub fn undo(&mut self, subject: Subject, copy: &CopyName, before: Before, turn: bool) {
        if let Some(n) = self.copies.get_mut(copy) {
            n.unsure = before.unsure;
        }
        if let Some(was) = before.returned.filter(|_| turn) {
            match was {
                Some(t) => self.returned.insert(subject, t),
                None => self.returned.remove(&subject),
            };
        }
    }
}

/// What the notes said before a check began.
pub struct Before {
    unsure: Option<Unsure>,
    returned: Option<Option<u64>>,
}

/// The state directory's files.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.into() }
    }

    /// The notes, or [`Notes::lost`] and why. `keep_aside`: move a damaged file out of the way
    /// (not in a dry run, which changes nothing).
    pub fn load(&self, keep_aside: bool) -> Result<(Notes, Option<String>)> {
        let path = self.dir.join("notes");
        step("read the notes").context("reading the keeper's notes")?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Notes::lost(), Some("there are none yet".into())));
            }
            // Not lost: a disk that can't be read now may be readable tomorrow.
            Err(e) => return Err(e).context("reading the keeper's notes"),
        };
        let parsed = unwrap(&bytes)
            .context("the checksum is wrong")
            .and_then(|b| Ok(serde_json::from_slice::<Notes>(b)?));
        match parsed {
            Ok(n) if n.format == FORMAT => Ok((n, None)),
            other => {
                let why = match other {
                    Ok(n) => format!("format {} is unknown", n.format),
                    Err(e) => format!("{e:#}"),
                };
                if keep_aside {
                    let aside = self.dir.join("notes.damaged");
                    std::fs::rename(&path, &aside).context("moving damaged notes aside")?;
                }
                Ok((Notes::lost(), Some(format!("{why}; kept as notes.damaged"))))
            }
        }
    }

    pub fn save(&self, n: &Notes) -> Result<()> {
        let body = serde_json::to_vec(n)?;
        replace(&self.dir.join("notes"), 0o600, &wrap(&body)).context("saving the keeper's notes")
    }

    /// `None` if there is none, or it is damaged: then only a new one ends that.
    pub fn load_baseline(&self) -> Result<Option<Baseline>> {
        step("read the baseline")?;
        let bytes = match std::fs::read(self.dir.join("baseline")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Self::baseline(&bytes))
    }

    fn baseline(bytes: &[u8]) -> Option<Baseline> {
        let body = unwrap(bytes)?;
        let line = body.iter().position(|b| *b == b'\n')?;
        let mains: Vec<(Subject, u64)> = serde_json::from_slice(&body[..line]).ok()?;
        let parts = body[line + 1..].chunks_exact(24).map(|e| {
            let (id, size) = e.split_at(16);
            Some((
                id.try_into().ok()?,
                u64::from_le_bytes(size.try_into().ok()?),
            ))
        });
        Some(Baseline {
            parts: parts.collect::<Option<_>>()?,
            mains: mains.into_iter().collect(),
        })
    }

    pub fn save_baseline(&self, b: &Baseline) -> Result<()> {
        let mains: Vec<_> = b.mains.iter().collect();
        // The items as one JSON line, then 24 bytes a part.
        let mut body = serde_json::to_vec(&mains)?;
        body.push(b'\n');
        for (id, size) in &b.parts {
            body.extend_from_slice(id);
            body.extend_from_slice(&size.to_le_bytes());
        }
        replace(&self.dir.join("baseline"), 0o600, &wrap(&body)).context("saving the baseline")
    }

    pub fn parts(&self, now: u64) -> Result<PartLog> {
        PartLog::open(&self.dir.join("parts"), now).context("the log of parts read back")
    }

    /// Mark in the log each file that isn't `there`, if that is all there is, and return all that
    /// are marked. In place, as the disk may be full; or else the log goes, so that all is read
    /// again, and why is returned too. Without a time `now` to rely on, the next run that has one
    /// dates the marks.
    pub fn mark_lost(
        &self,
        there: Option<&HashSet<[u8; 16]>>,
        now: Option<u64>,
    ) -> Result<(HashSet<[u8; 16]>, Option<std::io::Error>)> {
        let path = self.dir.join("parts");
        let bytes = match read_log(&path) {
            Ok(b) => b,
            Err(e) if there.is_none() => return Err(e.into()),
            Err(e) => return remove_log(&path).map(|()| (HashSet::new(), Some(e))),
        };
        let (mut marked, mut new) = (HashSet::new(), Vec::new());
        for (n, (_, file, day)) in entries(&bytes).enumerate() {
            let gone = there.is_some_and(|t| !t.contains(&file));
            if gone && day & LOST == 0 {
                new.push(n);
            }
            // Later entries win.
            match gone || day & LOST != 0 {
                true => marked.insert(file),
                false => marked.remove(&file),
            };
        }
        let day = now.map_or(u32::MAX, |now| LOST | (now / DAY) as u32);
        if !new.is_empty()
            && let Err(e) = mark(&path, &new, day)
        {
            remove_log(&path)?;
            return Ok((marked, Some(e)));
        }
        Ok((marked, None))
    }
}

/// A checksum line, then the body: catches a torn or bit-flipped file, not a forger (who, able
/// to write here, holds the keeper's keys too).
fn wrap(body: &[u8]) -> Vec<u8> {
    let mut out = format!("{:x}\n", Sha256::digest(body)).into_bytes();
    out.extend_from_slice(body);
    out
}

fn unwrap(bytes: &[u8]) -> Option<&[u8]> {
    let (sum, body) = bytes.split_at_checked(64)?;
    let body = body.strip_prefix(b"\n")?;
    (format!("{:x}", Sha256::digest(body)).as_bytes() == sum).then_some(body)
}

/// Put `bytes` at `path` so that a crash leaves the old file or the new one, whole.
pub fn replace(path: &Path, mode: u32, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("no directory")?;
    let tmp = path.with_extension("new");
    let put = write_synced(&tmp, mode, bytes)
        .and_then(|()| step("put a file in place"))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = put {
        // On a full disk what was written of it is in the way of everything else.
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    step("sync a directory")?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// A new file at `path`, in place of any left there, on disk when this returns.
fn write_synced(path: &Path, mode: u32, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    // Whatever the umask takes away.
    f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    // As on a disk that fills up: the file is there, and not what was to be in it.
    step("write a file")?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// A file version in 16 bytes.
pub fn part_id(id: &ObjectId, version: &str) -> [u8; 16] {
    short_hash(&[id.as_bytes(), version.as_bytes()])
}

pub fn short_hash(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    let mut out = [0; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    out
}

/// A part is read back once a year, or a bit sooner: by up to 60 days, set by its id, so that a
/// project first copied in one night isn't all due again in one night.
const REREAD_DAYS: u64 = 365;
const SPREAD_DAYS: u64 = 60;
/// Id, file and day.
const ENTRY: usize = 16 + 16 + 4;

/// Set in the day of an entry whose file was gone, the rest being the day that was seen.
const LOST: u32 = 1 << 31;
/// Longer than any lock runs: by then no verdict is left of a copy that went with the file
/// ([`follow`]), and one still seen to name it has been told bad.
const LOST_DAYS: u32 = 40;

fn read_log(path: &Path) -> std::io::Result<Vec<u8>> {
    step("read the log of parts")?;
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        read => read,
    }
}

fn remove_log(path: &Path) -> Result<()> {
    step("remove the log of parts")?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn entries(bytes: &[u8]) -> impl Iterator<Item = ([u8; 16], [u8; 16], u32)> + '_ {
    bytes.chunks_exact(ENTRY).map(|e| {
        let (mut id, mut file, mut day) = ([0; 16], [0; 16], [0; 4]);
        id.copy_from_slice(&e[..16]);
        file.copy_from_slice(&e[16..32]);
        day.copy_from_slice(&e[32..]);
        (id, file, u32::from_le_bytes(day))
    })
}

fn mark(path: &Path, new: &[usize], day: u32) -> std::io::Result<()> {
    step("change the log of parts")?;
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    for n in new {
        f.write_all_at(&day.to_le_bytes(), (n * ENTRY + 32) as u64)?;
    }
    f.sync_all()
}

/// Which files have been read back: `(id, file, day)`, 36 bytes each, appended. A part's id is
/// the hash of the whole entry naming it, key and checksums too, so an entry that names a good
/// file with a wrong key isn't taken as read. `file` is the version read ([`crate::reread`]).
pub struct PartLog {
    log: std::fs::File,
    read: HashMap<[u8; 16], ([u8; 16], u32)>,
    today: u32,
}

impl PartLog {
    fn open(path: &Path, now: u64) -> Result<Self> {
        let today = (now / DAY) as u32;
        let bytes = read_log(path)?;
        let mut read = HashMap::new();
        for (id, file, day) in entries(&bytes) {
            // Later entries win. A day still to come is damage, or a clock since put right. One
            // read too long ago stays: its file may yet be lost.
            let day = match day & LOST {
                0 if day > today => 0,
                0 => day,
                _ => LOST | today.min(day & !LOST),
            };
            read.insert(id, (file, day));
        }
        read.retain(|_, (_, day)| *day & LOST == 0 || today - (*day & !LOST) < LOST_DAYS);
        // Rewritten without the repeated ones and a torn last entry; the lost ones first, as a
        // file read again under another id is no longer lost.
        let mut kept = Vec::with_capacity(read.len() * ENTRY);
        for lost in [LOST, 0] {
            for (id, (file, day)) in read.iter().filter(|(_, (_, day))| day & LOST == lost) {
                kept.extend_from_slice(&entry(id, file, *day));
            }
        }
        replace(path, 0o600, &kept)?;
        let log = std::fs::OpenOptions::new().append(true).open(path)?;
        Ok(Self { log, read, today })
    }

    pub fn is_fresh(&self, id: &[u8; 16]) -> bool {
        let read = self.read.get(id);
        read.is_some_and(|(_, day)| day & LOST == 0 && fresh(id, *day, self.today))
    }

    pub fn add(&mut self, id: [u8; 16], file: [u8; 16]) -> Result<()> {
        step("add to the log of parts")?;
        self.log.write_all(&entry(&id, &file, self.today))?;
        self.read.insert(id, (file, self.today));
        Ok(())
    }
}

fn entry(id: &[u8; 16], file: &[u8; 16], day: u32) -> [u8; ENTRY] {
    let mut e = [0; ENTRY];
    e[..16].copy_from_slice(id);
    e[16..32].copy_from_slice(file);
    e[32..].copy_from_slice(&day.to_le_bytes());
    e
}

fn fresh(id: &[u8; 16], day: u32, today: u32) -> bool {
    let early = u64::from(id[0]) * SPREAD_DAYS / 256;
    u64::from(today - day) < REREAD_DAYS - early
}

/// Bring the notes in line with a complete listing: `listed` is every nightly copy with its
/// lock. A copy no longer there is forgotten, but not while its lock runs: [`vanished`] must
/// go on saying so.
pub fn follow(n: &mut Notes, listed: &HashMap<CopyName, u64>, subjects: &[Subject], now: u64) {
    n.copies
        .retain(|name, c| listed.contains_key(name) || c.locked_until > now);
    for (name, until) in listed {
        n.copies.entry(name.clone()).or_default().locked_until = *until;
    }
    let subjects: HashSet<&Subject> = subjects.iter().collect();
    n.tried.retain(|s, _| subjects.contains(s));
    n.since.retain(|s, _| subjects.contains(s));
    n.returned.retain(|s, _| subjects.contains(s));
}

/// Count this look at the copies that name a damaged part list. Lists that could be read end
/// the count, whatever else went wrong in this run; one the provider wouldn't serve leaves it as
/// it was, and so does a copy not seen, unless all there is was.
pub fn follow_unread(n: &mut Notes, inv: &Inventory, now: u64) {
    let mut seen = HashSet::new();
    for c in inv.copies.iter().filter(|c| !c.gone) {
        seen.insert(&c.name);
        let states = || c.lists.iter().map(|l| &inv.lists[*l as usize].state);
        if states().any(|s| matches!(s, ListState::Damaged(_))) {
            let looks = n.unread.entry(c.name.clone());
            looks.or_insert(Looks::first(now)).again(now);
        } else if !states().any(|s| matches!(s, ListState::Unfetched(_))) {
            n.unread.remove(&c.name);
        }
    }
    if inv.whole() {
        n.unread.retain(|name, _| seen.contains(name));
    }
}

/// Copies whose lock still runs, so that nobody can have deleted them, and that aren't listed.
pub fn vanished(n: &Notes, listed: &HashMap<CopyName, u64>, now: u64) -> usize {
    let slack = crate::view::CLOCK_SLACK;
    let gone = n
        .copies
        .iter()
        .filter(|(name, _)| !listed.contains_key(name));
    gone.filter(|(_, c)| c.locked_until > now + slack).count()
}

#[cfg(test)]
#[path = "notes_tests.rs"]
mod tests;
