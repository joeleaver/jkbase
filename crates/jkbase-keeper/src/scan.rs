//! Reading the buckets into an [`Inventory`]. Nothing here fails: what couldn't be read is a gap,
//! and a gap stops deletion ([`crate::rules::blocks`]) while what was read still gets its locks
//! extended.
//!
//! **In memory:** the listing and the lists' `u32`s ([`crate::view`]); envelopes and part lists
//! are opened a few at a time and dropped. **Requests:** a listing carries no lock dates, so one
//! retention read per version, [`LOCK_READS`] at a time (the trial saw about 530 a second).

use crate::checker::CopyKind;
use crate::config::Setup;
use crate::notes::short_hash;
use crate::view::*;
use futures_util::StreamExt;
use jkbase_backup::report::{CopyName, Subject};
use jkbase_backup::{CopyRecord, CopySchedule, FileRef, FileRole, names, record};
use jkbase_s3::{S3Client, VersionEntry, VersionKind};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const LOCK_READS: usize = 64;
/// Envelopes up to this size are opened [`OPENS`] at a time; a bigger one alone, so that even
/// the largest allowed ([`record::MAX_ENVELOPE`]) are never in memory together.
const SMALL_ENVELOPE: u64 = 1 << 20;
const OPENS: usize = 16;
const LIST_READS: usize = 4;
/// File references in all part lists: 1 GiB of them. 30 nights of brand-new lists for a million
/// files are a tenth of that.
const MAX_REFS: usize = 256 << 20;

/// A listed envelope or control-store version, not opened yet.
struct Head {
    side: Side,
    key: String,
    at: Listed,
}

/// Everything in both buckets.
pub async fn scan(s: &Setup, work: &Path) -> Inventory {
    let mut inv = Inventory::default();
    let mut heads = Vec::new();
    for (side, s3) in sides(s) {
        check_bucket_lock(side, s3, &mut inv).await;
        let mut page = |entries| {
            for e in entries {
                sort_in(side, e, &mut inv, &mut heads);
            }
            Ok(())
        };
        let listed = s3.for_each_version_page("", &mut page).await;
        match listed {
            Ok(()) if side == Side::Nightly => inv.nightly_listed = true,
            Ok(()) => {}
            Err(e) => inv
                .gaps
                .push(format!("bucket {} couldn't be listed: {e}", s3.bucket())),
        }
    }
    inv.files.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    read_locks(s, &mut inv, &mut heads).await;
    open_all(s, work, &mut inv, heads, false).await;
    inv
}

/// Add the records, notes and control-store copies that arrived since: what they name must
/// not go. Their files may be newer than the listing, so nothing they name counts as missing.
pub async fn refresh(s: &Setup, work: &Path, inv: &mut Inventory) {
    let known: HashSet<(Side, String)> = {
        let copies = inv.copies.iter();
        let copies = copies.map(|c| (c.side, at(&c.name.record, &c.name.version_id)));
        let notes = inv.notes.iter();
        let notes = notes.map(|n| (Side::Nightly, at(&n.key, &n.at.version)));
        let bad = inv.unreadable.iter();
        let bad = bad.flat_map(|u| {
            let name = at(&u.key, &u.at.version);
            [(Side::Nightly, name.clone()), (Side::Hourly, name)]
        });
        copies.chain(notes).chain(bad).collect()
    };
    let mut heads = Vec::new();
    for (side, s3) in sides(s) {
        for prefix in [names::RECORDS, names::RETIRE_NOTES, names::CONTROL_STORE] {
            let mut fresh = Inventory::default();
            let mut page = |entries: Vec<VersionEntry>| {
                for e in entries {
                    let new = !known.contains(&(side, at(&e.key, &e.version_id)));
                    if new && e.kind == VersionKind::Object {
                        sort_in(side, e, &mut fresh, &mut heads);
                    }
                }
                Ok(())
            };
            let listed = s3.for_each_version_page(prefix, &mut page).await;
            if let Err(e) = listed {
                inv.gaps
                    .push(format!("new copies couldn't be listed again: {e}"));
            }
        }
    }
    let mut none = Inventory::default();
    read_locks(s, &mut none, &mut heads).await;
    inv.gaps.append(&mut none.gaps);
    open_all(s, work, inv, heads, true).await;
}

pub fn sides(s: &Setup) -> impl Iterator<Item = (Side, &S3Client)> {
    let hourly = s.hourly.iter().map(|h| (Side::Hourly, h));
    std::iter::once((Side::Nightly, &s.nightly)).chain(hourly)
}

pub fn client(s: &Setup, side: Side) -> &S3Client {
    match side {
        Side::Nightly => &s.nightly,
        Side::Hourly => s.hourly.as_ref().unwrap_or(&s.nightly),
    }
}

/// The rules count on every upload being locked for its bucket's days.
async fn check_bucket_lock(side: Side, s3: &S3Client, inv: &mut Inventory) {
    let why = match s3.bucket_lock().await {
        Ok(l)
            if l.enabled
                && l.mode.as_deref() == Some("COMPLIANCE")
                && l.days == Some(side.days()) =>
        {
            return;
        }
        Ok(l) => format!("is {l:?}"),
        Err(e) => format!("couldn't be read: {e}"),
    };
    inv.gaps.push(format!(
        "the lock of bucket {} should be Compliance, {} days, and {why}",
        s3.bucket(),
        side.days()
    ));
}

fn sort_in(side: Side, e: VersionEntry, inv: &mut Inventory, heads: &mut Vec<Head>) {
    if e.kind == VersionKind::DeleteMarker {
        inv.markers.push(Marker {
            side,
            key: e.key,
            version: e.version_id,
        });
        return;
    }
    let listed = Listed {
        version: e.version_id.into(),
        uploaded: e.last_modified,
        size: e.size,
        lock: Lock::default(),
    };
    if let Some(id) = names::parse_object(&e.key) {
        inv.files.push(FileVersion {
            side,
            id,
            at: listed,
            gone: false,
        });
        return;
    }
    let ours = e.key.starts_with(names::RECORDS)
        || e.key == names::CONTROL_STORE
        || (side == Side::Nightly && e.key.starts_with(names::RETIRE_NOTES));
    if ours {
        heads.push(Head {
            side,
            key: e.key,
            at: listed,
        });
    } else {
        inv.strangers.push(at(&e.key, &listed.version));
    }
}

async fn read_locks(s: &Setup, inv: &mut Inventory, heads: &mut [Head]) {
    let mut failed = (0u64, String::new());
    let files = inv
        .files
        .iter_mut()
        .map(|f| (f.side, names::object(&f.id), &mut f.at));
    let heads = heads.iter_mut().map(|h| (h.side, h.key.clone(), &mut h.at));
    let mut reads = futures_util::stream::iter(files.chain(heads))
        .map(|(side, key, at)| async move {
            match client(s, side).get_retention(&key, &at.version).await {
                Ok(Some(r)) => {
                    at.lock = Lock {
                        until: r.retain_until,
                        compliance: r.mode == "COMPLIANCE",
                    };
                    None
                }
                Ok(None) => None,
                Err(e) => Some(format!("{key}: {e}")),
            }
        })
        .buffer_unordered(LOCK_READS);
    while let Some(r) = reads.next().await {
        if let Some(e) = r {
            failed.0 += 1;
            failed.1 = e;
        }
    }
    drop(reads);
    if failed.0 > 0 {
        inv.gaps.push(format!(
            "{} locks couldn't be read, the last {}",
            failed.0, failed.1
        ));
    }
}

/// An opened envelope, reduced to what the rules need.
enum Opened {
    Note(jkbase_backup::ItemId),
    Copy(CopyRecord),
    Unreadable(String),
    Gap(String),
}

async fn open(s: &Setup, h: &Head) -> Opened {
    let s3 = client(s, h.side);
    let name = at(&h.key, &h.at.version);
    // The report refuses names that aren't plain; a server that writes one isn't ours.
    if !h.key.bytes().all(|b| b.is_ascii_graphic()) || h.key.len() > 200 {
        return Opened::Unreadable("its name isn't one a server gives".into());
    }
    let sealed = match jkbase_backup::fetch_envelope(s3, &h.key, &h.at.version).await {
        Ok(b) => b,
        // Refused by its listed size, before a byte of it is read: nobody writes one so big.
        Err(_) if h.at.size > record::MAX_ENVELOPE => {
            return Opened::Unreadable("it is larger than any record".into());
        }
        Err(e) => return Opened::Gap(format!("{name} couldn't be fetched: {e}")),
    };
    let opened = if h.key.starts_with(names::RETIRE_NOTES) {
        record::open_retire_note(&s.identity, &sealed).map(|n| Opened::Note(n.item))
    } else {
        record::open_record(&s.identity, &sealed).map(Opened::Copy)
    };
    opened.unwrap_or_else(|e| Opened::Unreadable(e.to_string()))
}

async fn open_all(s: &Setup, work: &Path, inv: &mut Inventory, heads: Vec<Head>, late: bool) {
    let mut lists = Lists::default();
    let (small, big): (Vec<Head>, Vec<Head>) = heads
        .into_iter()
        .partition(|h| h.at.size <= SMALL_ENVELOPE || h.key == names::CONTROL_STORE);
    for (heads, at_once) in [(small, OPENS), (big, 1)] {
        let mut opens = futures_util::stream::iter(heads)
            .map(|h| async move {
                match h.key == names::CONTROL_STORE {
                    true => (h, None),
                    false => {
                        let o = open(s, &h).await;
                        (h, Some(o))
                    }
                }
            })
            .buffer_unordered(at_once);
        while let Some((h, opened)) = opens.next().await {
            place(s, inv, &mut lists, h, opened, late);
        }
    }
    expand(s, work, inv, lists).await;
}

/// Part lists still to read, each once: by the whole reference naming it, as a second record
/// could name the same file with a wrong key.
#[derive(Default)]
struct Lists {
    known: HashMap<[u8; 16], u32>,
    wanted: Vec<(u32, Side, FileRef)>,
}

fn place(
    s: &Setup,
    inv: &mut Inventory,
    lists: &mut Lists,
    h: Head,
    opened: Option<Opened>,
    late: bool,
) {
    let name = CopyName {
        record: h.key.clone(),
        version_id: h.at.version.to_string(),
    };
    let r = match opened {
        None => {
            inv.copies.push(CopyView {
                side: h.side,
                name,
                at: h.at,
                subject: Subject::ControlStore,
                kind: CopyKind::ControlStore,
                misplaced: false,
                main: None,
                files: vec![],
                lists: vec![],
                missing: 0,
                late,
                gone: false,
            });
            return;
        }
        Some(Opened::Copy(r)) => r,
        Some(Opened::Note(item)) => {
            inv.notes.push(NoteView {
                key: h.key,
                at: h.at,
                item,
                gone: false,
            });
            return;
        }
        Some(Opened::Unreadable(why)) => {
            inv.unreadable.push(Unreadable {
                discarded: s.discard.contains(&at(&h.key, &h.at.version)),
                side: h.side,
                key: h.key,
                at: h.at,
                why,
                gone: false,
            });
            return;
        }
        Some(Opened::Gap(why)) => return inv.gaps.push(why),
    };
    let mut c = CopyView {
        side: h.side,
        name,
        at: h.at,
        subject: Subject::Item(r.item),
        kind: CopyKind::Item(r.kind),
        misplaced: (r.schedule == CopySchedule::Hourly) != (h.side == Side::Hourly),
        main: None,
        files: Vec::with_capacity(r.files.len()),
        lists: vec![],
        missing: 0,
        late,
        gone: false,
    };
    for f in &r.files {
        // An hourly copy's record, index and own list are beside it; the nightly lists it names,
        // and every part, are in the nightly bucket.
        let found = resolve(inv, h.side, f).or_else(|| resolve(inv, Side::Nightly, f));
        match found {
            Some(i) => c.files.push(i),
            None => c.missing += u32::from(!late),
        }
        if f.role == FileRole::Main {
            c.main = found;
        }
        // One not listed can't be read, except a late copy's: it may be new, and name old parts.
        if f.role == FileRole::PartList && (found.is_some() || late) {
            let side = found.map_or(h.side, |i| inv.files[i as usize].side);
            c.lists.push(lists.want(inv, side, f));
        }
    }
    inv.copies.push(c);
}

fn resolve(inv: &Inventory, side: Side, f: &FileRef) -> Option<u32> {
    let i = inv.find(side, &f.id, &f.version_id)?;
    (inv.files[i as usize].at.size == f.sealed_size).then_some(i)
}

impl Lists {
    fn want(&mut self, inv: &mut Inventory, side: Side, f: &FileRef) -> u32 {
        *self.known.entry(ref_id(f)).or_insert_with(|| {
            inv.lists.push(ListView {
                files: vec![],
                missing: 0,
                bad: None,
            });
            let i = inv.lists.len() as u32 - 1;
            self.wanted.push((i, side, f.clone()));
            i
        })
    }
}

/// Everything a record says of one file, key and checksums included, in 16 bytes.
pub fn ref_id(f: &FileRef) -> [u8; 16] {
    let json = zeroize::Zeroizing::new(serde_json::to_vec(f).unwrap_or_default());
    short_hash(&[&json])
}

async fn expand(s: &Setup, work: &Path, inv: &mut Inventory, lists: Lists) {
    let mut total: usize = inv.lists.iter().map(|l| l.files.len()).sum();
    let mut reads = futures_util::stream::iter(lists.wanted)
        .map(|(i, side, f)| async move {
            let mut r = jkbase_backup::fetch_part_list(client(s, side), &f, work).await;
            // A late copy's list, not in the listing, could be in either bucket.
            if matches!(&r, Err(jkbase_backup::Error::S3(_))) && side == Side::Hourly {
                r = jkbase_backup::fetch_part_list(&s.nightly, &f, work).await;
            }
            (i, f.id, r)
        })
        .buffer_unordered(LIST_READS);
    while let Some((i, id, r)) = reads.next().await {
        let entries = match r {
            Ok(e) if total + e.len() <= MAX_REFS => e,
            Ok(_) => {
                inv.gaps.push("the copies name too many files".into());
                continue;
            }
            Err(e) if e.is_copy_fault() => {
                inv.lists[i as usize].bad = Some(format!("a part list can't be read: {e}"));
                continue;
            }
            Err(e) => {
                let name = names::object(&id);
                inv.gaps
                    .push(format!("part list {name} couldn't be fetched: {e}"));
                continue;
            }
        };
        total += entries.len();
        let found: Vec<Option<u32>> = entries
            .iter()
            .map(|f| resolve(inv, Side::Nightly, f))
            .collect();
        let l = &mut inv.lists[i as usize];
        l.missing = found.iter().filter(|f| f.is_none()).count() as u32;
        l.files = found.into_iter().flatten().collect();
        l.files.shrink_to_fit();
    }
}
