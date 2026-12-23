//! The keeper's own notes: what passed and when. Three files in the state directory:
//!
//! - `notes`: verdicts, tries, the report counter, growth. Rewritten whole, atomically, after
//!   every check, with a checksum: a torn or edited file reads as *lost*, never as other facts.
//! - `parts`: which parts were read back and when, appended to as they are, so a check cut
//!   short doesn't start over. Losing it, or any entry, only means reading parts again.
//! - `baseline`: what the newest good copies held yesterday ([`crate::growth`]). Losing it costs
//!   one day's comparison.
//!
//! **Lost notes** (a first run is the same thing): [`Notes::rebuilding`] is set, and nothing is
//! deleted until every item has been checked again. A file that is there but can't be trusted is
//! kept aside for a person, not overwritten.

use crate::growth::{Baseline, Growth};
use crate::rules::{Known, Verdicts};
use crate::view::{Inventory, ListState};
use anyhow::{Context, Result};
use jkbase_backup::report::{CopyName, Subject};
use jkbase_seal::ObjectId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const FORMAT: u32 = 1;

/// The last check of one copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checked {
    pub good: bool,
    pub unix: u64,
    pub why: Option<String>,
}

/// Checks of a copy that came to nothing, with none since that came to a verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unsure {
    pub since: u64,
    pub last: u64,
    /// Why the last did.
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
    /// When each item was last tried, whatever came of it: the longest untried goes first.
    #[serde(with = "as_list")]
    pub tried: HashMap<Subject, u64>,
    pub growth: Growth,
    /// Copies in either bucket that name a damaged part list, and since when every whole look
    /// at the buckets has found it so.
    #[serde(with = "as_list", default)]
    pub unread: HashMap<CopyName, u64>,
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
            growth: Growth::default(),
            unread: HashMap::new(),
        }
    }

    pub fn verdicts(&self) -> Verdicts {
        let known = |n: &CopyNote| Known {
            good: n.checked.as_ref().map(|c| c.good),
            ever_good: n.ever_good,
            unread_since: None,
        };
        let copies = self.copies.iter();
        let mut all: Verdicts = copies.map(|(k, n)| (k.clone(), known(n))).collect();
        for (k, since) in &self.unread {
            all.entry(k.clone()).or_default().unread_since = Some(*since);
        }
        all
    }

    pub fn record(&mut self, copy: &CopyName, checked: Checked) {
        let n = self.copies.entry(copy.clone()).or_default();
        n.ever_good |= checked.good;
        n.checked = Some(checked);
        n.unsure = None;
    }

    /// A check of `copy` ended without a verdict. The one it had, if any, stands.
    pub fn unsure(&mut self, copy: &CopyName, now: u64, why: String) {
        let n = self.copies.entry(copy.clone()).or_default();
        let since = n.unsure.as_ref().map_or(now, |u| u.since);
        let last = now;
        n.unsure = Some(Unsure { since, last, why });
    }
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

    pub fn load_baseline(&self) -> Option<Baseline> {
        let bytes = std::fs::read(self.dir.join("baseline")).ok()?;
        let body = unwrap(&bytes)?;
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
    let put = write_synced(&tmp, mode, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = put {
        // On a full disk what was written of it is in the way of everything else.
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// A new file at `path`, in place of any left there, on disk when this returns.
pub(crate) fn write_synced(path: &Path, mode: u32, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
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
/// Id and day.
const ENTRY: usize = 16 + 4;

/// Which parts have been read back: `(hash of the whole entry naming it, day)`, 20 bytes each,
/// appended. The hash covers the key and checksums too, so an entry that names a good file with
/// a wrong key isn't taken as read.
pub struct PartLog {
    file: std::fs::File,
    days: HashMap<[u8; 16], u32>,
    today: u32,
}

impl PartLog {
    fn open(path: &Path, now: u64) -> Result<Self> {
        let today = (now / crate::view::DAY) as u32;
        let mut bytes = Vec::new();
        match std::fs::File::open(path) {
            Ok(mut f) => drop(f.read_to_end(&mut bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut days = HashMap::new();
        for e in bytes.chunks_exact(ENTRY) {
            let (id, day) = e.split_at(16);
            let id: [u8; 16] = id.try_into()?;
            let day = u32::from_le_bytes(day.try_into()?);
            // Later entries win. A day still to come is damage, or a clock since put right.
            if day <= today && fresh(&id, day, today) {
                days.insert(id, day);
            }
        }
        // Rewritten without the stale and repeated ones, and without a torn last entry.
        let kept: Vec<u8> = days
            .iter()
            .flat_map(|(id, day)| id.iter().copied().chain(day.to_le_bytes()))
            .collect();
        replace(path, 0o600, &kept)?;
        let file = std::fs::OpenOptions::new().append(true).open(path)?;
        Ok(Self { file, days, today })
    }

    pub fn is_fresh(&self, id: &[u8; 16]) -> bool {
        self.days.contains_key(id)
    }

    pub fn add(&mut self, id: [u8; 16]) -> Result<()> {
        let mut e = [0; ENTRY];
        e[..16].copy_from_slice(&id);
        e[16..].copy_from_slice(&self.today.to_le_bytes());
        self.file.write_all(&e)?;
        self.days.insert(id, self.today);
        Ok(())
    }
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
    n.tried.retain(|s, _| subjects.contains(s));
}

/// Note which copies name a damaged part list. One read again, or gone, is forgotten and would
/// start anew; but not on the word of an incomplete look.
pub fn follow_unread(n: &mut Notes, inv: &Inventory, now: u64) {
    let damaged = |l: &u32| matches!(inv.lists[*l as usize].state, ListState::Damaged(_));
    let copies = inv.copies.iter().filter(|c| !c.gone);
    let found: HashSet<&CopyName> = copies
        .filter(|c| c.lists.iter().any(damaged))
        .map(|c| &c.name)
        .collect();
    if inv.gaps.is_empty() {
        n.unread.retain(|name, _| found.contains(name));
    }
    for name in found {
        n.unread.entry(name.clone()).or_insert(now);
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
