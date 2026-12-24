//! Reading the buckets into an [`Inventory`]. Nothing here fails: what couldn't be read is a gap,
//! and a gap stops deletion ([`crate::rules::blocks`]) while what was read still gets its locks
//! extended.
//!
//! **Order.** The server goes on sending while this reads, always a copy's files before its
//! record. So records are listed first and everything after: what a record of the first listing
//! names and the second lacks isn't there, and one only in the second may name newer files.
//! Either way a part list is asked for by name before it is passed over.
//!
//! **In memory:** the listing and the lists' `u32`s ([`crate::view`]); envelopes and part lists
//! are opened a few at a time and dropped. **Requests:** a listing carries no lock dates, so one
//! retention read per version, [`LOCK_READS`] at a time (the trial saw about 530 a second).

use crate::checker::CopyKind;
use crate::config::Setup;
use crate::notes::{Store, short_hash};
use crate::reread::Finder;
use crate::view::*;
use futures_util::StreamExt;
use jkbase_backup::report::{CopyName, Subject};
use jkbase_backup::{CopyRecord, CopySchedule, Error, FileRef, FileRole, names, record};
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
    /// It wasn't there before the files were listed.
    late: bool,
}

/// Where all but the files are.
const HEADS: [&str; 3] = [names::RECORDS, names::RETIRE_NOTES, names::CONTROL_STORE];

/// Everything in both buckets.
pub async fn scan(s: &Setup, work: &Path) -> Inventory {
    let mut inv = Inventory {
        hourly_listed: s.hourly.is_none(),
        ..Inventory::default()
    };
    let mut heads = Vec::new();
    let mut early = list_heads(s, &mut inv.gaps).await;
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
            Ok(()) => inv.hourly_listed = true,
            Err(e) => inv
                .gaps
                .push(format!("bucket {} couldn't be listed: {e}", s3.bucket())),
        }
    }
    inv.files.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    for h in &mut heads {
        h.late = !early.remove(&(h.side, at(&h.key, &h.at.version)));
    }
    if early.iter().any(|(side, _)| *side == Side::Nightly) {
        inv.nightly_listed = false;
    }
    if early.iter().any(|(side, _)| *side == Side::Hourly) {
        inv.hourly_listed = false;
    }
    if !early.is_empty() && inv.gaps.is_empty() {
        inv.gaps.push(format!(
            "{} records listed at first were not listed again",
            early.len()
        ));
    }
    read_locks(s, &mut inv, &mut heads).await;
    open_all(s, work, &mut inv, heads).await;
    let whole = |c: &CopyView| {
        let mut lists = c.lists.iter().map(|l| &inv.lists[*l as usize]);
        lists.all(|l| l.state != ListState::Unlisted)
    };
    if !inv.copies.iter().all(|c| c.discarded || whole(c)) {
        inv.nightly_listed = false;
    }
    inv
}

/// The records, notes and control-store copies there are, by name alone.
async fn list_heads(s: &Setup, gaps: &mut Vec<String>) -> HashSet<(Side, String)> {
    let mut found = HashSet::new();
    for (side, s3) in sides(s) {
        for prefix in HEADS {
            let mut page = |entries: Vec<VersionEntry>| {
                let objects = entries.iter().filter(|e| e.kind == VersionKind::Object);
                let ours = objects.filter(|e| is_head(side, &e.key));
                found.extend(ours.map(|e| (side, at(&e.key, &e.version_id))));
                Ok(())
            };
            if let Err(e) = s3.for_each_version_page(prefix, &mut page).await {
                gaps.push(format!("bucket {} couldn't be listed: {e}", s3.bucket()));
            }
        }
    }
    found
}

fn is_head(side: Side, key: &str) -> bool {
    key.starts_with(names::RECORDS)
        || key == names::CONTROL_STORE
        || (side == Side::Nightly && key.starts_with(names::RETIRE_NOTES))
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
        for prefix in HEADS {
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
    open_all(s, work, inv, heads).await;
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
    if is_head(side, &e.key) {
        heads.push(Head {
            side,
            key: e.key,
            at: listed,
            late: true,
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
    // No request can name an odd one: its lock stays unknown, and nothing is ever done to it.
    let (plain, odd): (Vec<&mut Head>, Vec<&mut Head>) =
        heads.iter_mut().partition(|h| is_plain(h));
    for h in odd {
        h.at.lock = Lock::UNKNOWN;
    }
    let heads = plain.into_iter();
    let heads = heads.map(|h| (h.side, h.key.clone(), &mut h.at));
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

fn copy_name(h: &Head) -> CopyName {
    CopyName {
        record: h.key.clone(),
        version_id: h.at.version.to_string(),
    }
}

/// Whether its name can be asked for and put in a report, by the report's own rule: one it
/// refuses would leave what this run did untold.
fn is_plain(h: &Head) -> bool {
    match h.key.starts_with(names::RETIRE_NOTES) {
        true => names::is_plain(&h.key, names::RETIRE_NOTES),
        false => copy_name(h).validate().is_ok(),
    }
}

async fn open(s: &Setup, h: &Head) -> Opened {
    let s3 = client(s, h.side);
    let name = at(&h.key, &h.at.version);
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

async fn open_all(s: &Setup, work: &Path, inv: &mut Inventory, heads: Vec<Head>) {
    let mut lists = Lists::default();
    let (small, big): (Vec<Head>, Vec<Head>) = heads
        .into_iter()
        .partition(|h| h.at.size <= SMALL_ENVELOPE || h.key == names::CONTROL_STORE);
    for (heads, at_once) in [(small, OPENS), (big, 1)] {
        let mut opens = futures_util::stream::iter(heads)
            .map(|h| async move {
                let opened = if !is_plain(&h) {
                    Some(Opened::Unreadable(
                        "its name isn't one a server gives".into(),
                    ))
                } else if h.key == names::CONTROL_STORE {
                    None
                } else {
                    Some(open(s, &h).await)
                };
                (h, opened)
            })
            .buffer_unordered(at_once);
        while let Some((h, opened)) = opens.next().await {
            place(s, inv, &mut lists, h, opened);
        }
    }
    expand(s, work, inv, lists).await;
}

/// Part lists still to read, each once: by the whole reference naming it, as a second record
/// could name the same file with a wrong key.
#[derive(Default)]
struct Lists {
    /// Its place in [`Inventory::lists`], and in `wanted` if it is to be read.
    known: HashMap<[u8; 16], (u32, Option<usize>)>,
    wanted: Vec<Wanted>,
}

struct Wanted {
    list: u32,
    side: Side,
    file: FileRef,
    listed: bool,
    /// A copy that isn't late names it, so if it is there the listing should have shown it.
    due: bool,
    /// Only copies a person gave up name it.
    given_up: bool,
}

fn place(s: &Setup, inv: &mut Inventory, lists: &mut Lists, h: Head, opened: Option<Opened>) {
    let name = copy_name(&h);
    let late = h.late;
    let discarded = {
        // As it is, or as the report shows it: that is what a person has to go by.
        let name = at(&h.key, &h.at.version);
        s.discard.contains(&name) || s.discard.contains(&plain(&name))
    };
    let r = match opened {
        None => {
            inv.copies.push(CopyView {
                side: h.side,
                name,
                at: h.at,
                subject: Subject::ControlStore,
                kind: CopyKind::ControlStore,
                owner: None,
                misplaced: false,
                main: None,
                files: vec![],
                lists: vec![],
                missing: 0,
                late,
                discarded,
                uncheckable: false,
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
                discarded,
                side: h.side,
                key: h.key,
                at: h.at,
                why,
                unfetched: false,
                gone: false,
            });
            return;
        }
        Some(Opened::Gap(why)) if discarded => {
            inv.unreadable.push(Unreadable {
                discarded,
                side: h.side,
                key: h.key,
                at: h.at,
                why,
                unfetched: true,
                gone: false,
            });
            return;
        }
        Some(Opened::Gap(why)) => {
            inv.gaps.push(why);
            inv.unfetched.push(name);
            return;
        }
    };
    let mut c = CopyView {
        side: h.side,
        name,
        at: h.at,
        subject: Subject::Item(r.item),
        kind: CopyKind::Item(r.kind),
        owner: r.owner,
        misplaced: (r.schedule == CopySchedule::Hourly) != (h.side == Side::Hourly),
        main: None,
        files: Vec::with_capacity(r.files.len()),
        lists: vec![],
        missing: 0,
        late,
        discarded,
        uncheckable: false,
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
        // Asked for also if it wasn't listed: what it names may be old, and must not go.
        if f.role == FileRole::PartList {
            c.lists.push(lists.want(inv, &c, f, found));
        }
    }
    inv.copies.push(c);
}

fn resolve(inv: &Inventory, side: Side, f: &FileRef) -> Option<u32> {
    let i = inv.find(side, &f.id, &f.version_id)?;
    (inv.files[i as usize].at.size == f.sealed_size).then_some(i)
}

impl Lists {
    /// The list `f`, listed as `found` or not, that the copy `c` names.
    fn want(&mut self, inv: &mut Inventory, c: &CopyView, f: &FileRef, found: Option<u32>) -> u32 {
        let (side, due) = (c.side, !c.late);
        let id = ref_id(f);
        if let Some((list, wanted)) = self.known.get(&id) {
            if let Some(w) = wanted {
                self.wanted[*w].due |= due;
                self.wanted[*w].given_up &= c.discarded;
            }
            return *list;
        }
        let list = inv.lists.len() as u32;
        // Listed with another size, it isn't what the record says, whatever is in it.
        let other = [side, Side::Nightly]
            .iter()
            .any(|s| inv.find(*s, &f.id, &f.version_id).is_some());
        let (state, wanted) = match found.is_none() && other {
            true => {
                let why = "it is there in another size".into();
                (ListState::Damaged(why), None)
            }
            false => {
                self.wanted.push(Wanted {
                    list,
                    side: found.map_or(side, |i| inv.files[i as usize].side),
                    file: f.clone(),
                    listed: found.is_some(),
                    due,
                    given_up: c.discarded,
                });
                (ListState::Read, Some(self.wanted.len() - 1))
            }
        };
        self.known.insert(id, (list, wanted));
        inv.lists.push(ListView {
            files: vec![],
            missing: 0,
            state,
        });
        list
    }
}

/// Everything a record says of one file, key and checksums included, in 16 bytes.
pub fn ref_id(f: &FileRef) -> [u8; 16] {
    let json = zeroize::Zeroizing::new(serde_json::to_vec(f).unwrap_or_default());
    short_hash(&[&json])
}

/// Whether the provider says there is no such version (or that no version could be called that).
/// A key without permission, a busy provider or a broken connection says nothing.
fn is_absent(e: &Error) -> bool {
    let Error::S3(e) = e else { return false };
    e.status()
        .is_some_and(|s| matches!(s.as_u16(), 400 | 404 | 405))
}

/// A list that was fetched and can't be read. Only what can never be read by anyone is damaged:
/// anything else that is wrong with bytes that are the writer's own may be this program's age.
fn unread(e: Error) -> ListState {
    use jkbase_seal::SealError;
    match e {
        Error::Mismatch { .. } | Error::Seal(SealError::Auth) => ListState::Damaged(e.to_string()),
        _ => ListState::Unknown(e.to_string()),
    }
}

async fn expand(s: &Setup, work: &Path, inv: &mut Inventory, mut lists: Lists) {
    // In order, so that if there are too many files it is always the same lists that aren't read:
    // those of copies given up, then the largest. Giving up the copies named makes room.
    let order = |w: &Wanted| (w.given_up, w.file.sealed_size);
    lists.wanted.sort_by_key(order);
    let mut total: usize = inv.lists.iter().map(|l| l.files.len()).sum();
    let gone = lists.wanted.iter().any(|w| !w.listed && w.due)
        || inv.lists.iter().any(|l| l.bad().is_some());
    let mut lost = Finder::new(Store::new(&s.state_dir), gone);
    let mut reads = futures_util::stream::iter(lists.wanted)
        .map(|w| async move {
            let mut r = jkbase_backup::fetch_part_list(client(s, w.side), &w.file, work).await;
            // One not in the listing could be in either bucket.
            if matches!(&r, Err(e) if !w.listed && is_absent(e)) && w.side == Side::Hourly {
                r = jkbase_backup::fetch_part_list(&s.nightly, &w.file, work).await;
            }
            (w, r)
        })
        .buffered(LIST_READS);
    while let Some((w, r)) = reads.next().await {
        let l = &mut inv.lists[w.list as usize];
        let entries = match r {
            Ok(e) if total + e.len() <= MAX_REFS => e,
            Ok(_) => {
                l.state = ListState::Unfetched("the copies name too many files".into());
                continue;
            }
            Err(e) if !w.listed && is_absent(&e) => {
                l.state = ListState::Damaged("it isn't there".into());
                continue;
            }
            Err(e) if e.is_copy_fault() => {
                l.state = unread(e);
                continue;
            }
            Err(e) => {
                l.state = ListState::Unfetched(e.to_string());
                continue;
            }
        };
        total += entries.len();
        let found: Vec<Option<u32>> = entries
            .iter()
            .map(|f| {
                let found = resolve(inv, Side::Nightly, f);
                lost.see(f, found.is_some());
                found
            })
            .collect();
        let l = &mut inv.lists[w.list as usize];
        if !w.listed && w.due {
            l.state = ListState::Unlisted;
        }
        l.missing = found.iter().filter(|f| f.is_none()).count() as u32;
        l.files = found.into_iter().flatten().collect();
        l.files.shrink_to_fit();
    }
    inv.reread = lost.end();
}
