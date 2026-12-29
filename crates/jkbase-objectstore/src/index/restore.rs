//! Taking an off-host index copy back as a project's index, for a hand restore.
//!
//! The copy is untrusted input: whoever could write the backup bucket (or forge a record, whose
//! recipients are public keys) chose its bytes, and every name in it is a tenant's. So
//! [`check_backup_copy`] holds it to exactly what [`Index::backup_snapshot`] writes, on a scratch
//! file, before anything is fetched or installed by it. One rule broken refuses the whole copy: an
//! honest one breaks none, and a repair here would be a guess.
//!
//! - **Ids become paths**, so each passes `check_id`; keys and buckets the rules a PUT applies.
//! - **Every local segment has exactly one sent file** of its size, owned by the version naming
//!   it, and nothing else is listed: what the restore fetches is what the index will read.
//! - **Counters are recounted, never believed**: they meter the tenant.

use super::backup::*;
use super::backup_copy::COPIED_SEQ;
use super::backup_view::{Fate, TABLE_FATES, check_remote_rows, meta_fate};
use super::mover::SWAP_SEQ;
use super::snapshot::{MAX_SEQ_BUMP, check_tables};
use super::*;
use crate::segments::check_id;
use crate::store::{NamedObject, validate_bucket, validate_key};
use redb::{ReadTransaction, TableHandle};
use std::collections::{BTreeSet, HashSet};
use std::io;

/// What a checked index copy holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckedCopy {
    pub objects: u64,
    /// Objects whose bytes are in the slow tier: no part of the backup holds them.
    pub remote_objects: u64,
    /// Local segments, one off-host file each.
    pub parts: u64,
    /// Their bytes once opened: what the restored root needs on disk.
    pub part_bytes: u64,
}

fn refuse(why: impl std::fmt::Display) -> ObjectError {
    ObjectError::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("restored index: {why}"),
    ))
}

/// A refusal of something whole that this version doesn't know: a newer one may. The inner error
/// of an [`ObjectError::Io`]; a restore refuses it like any other.
#[derive(Debug)]
pub(super) struct NotOurs(String);

impl std::fmt::Display for NotOurs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotOurs {}

impl NotOurs {
    fn error(why: String) -> ObjectError {
        ObjectError::Io(io::Error::new(io::ErrorKind::InvalidData, Self(why)))
    }

    pub(super) fn is(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|e| e.is::<Self>())
    }

    /// `refusal` of a row that didn't parse, if the row is whole JSON: another shape, not damage.
    fn if_whole(row: &[u8], refusal: ObjectError) -> ObjectError {
        match serde_json::from_slice::<serde::de::IgnoredAny>(row) {
            Ok(_) => Self::error(refusal.to_string()),
            Err(_) => refusal,
        }
    }
}

/// `row` as a `T`; `refusal` if there is no row or it isn't one.
fn parsed<T: serde::de::DeserializeOwned>(
    row: Option<&[u8]>,
    refusal: impl FnOnce() -> ObjectError,
) -> Result<T> {
    let row = match row {
        Some(row) => row,
        None => return Err(refusal()),
    };
    serde_json::from_slice(row).map_err(|_| NotOurs::if_whole(row, refusal()))
}

/// Check the index copy at `path` (module docs), which must hold swap sequence `seq`, then
/// rewrite its derived rows from what it names. `path` is the caller's own scratch file: it is
/// opened for writing and changed only once every check passed. Blocking.
pub fn check_backup_copy(path: &Path, seq: u64) -> Result<CheckedCopy> {
    check_copy(&db_builder().open(path)?, seq)
}

pub(super) fn check_copy(db: &Database, seq: u64) -> Result<CheckedCopy> {
    let r = db.begin_read()?;
    check_tables(&r).map_err(|e| NotOurs::error(e.to_string()))?;
    check_meta(&r, seq)?;
    for t in r.list_tables()? {
        let emptied = TABLE_FATES
            .iter()
            .any(|(n, f)| *n == t.name() && *f == Fate::Emptied);
        if emptied && !r.open_untyped_table(t.clone())?.is_empty()? {
            return Err(refuse(format!("table {} is not empty", t.name())));
        }
    }
    let mut buckets = HashSet::new();
    for item in r.open_table(BUCKETS)?.iter()? {
        let (k, v) = item?;
        validate_bucket(k.value())?;
        parsed::<BucketRow>(Some(v.value()), || {
            refuse(format!("bucket {:?} does not parse", k.value()))
        })?;
        buckets.insert(k.value().to_string());
    }
    let (found, named_bytes) = check_objects(&r, &buckets)?;
    drop(r);
    let w = db.begin_write()?;
    {
        let mut m = w.open_table(META)?;
        for k in tier::TOTALS_META {
            m.remove(k)?;
        }
        m.insert(NAMED_BYTES, named_bytes)?;
        m.insert(NAMED_FILES, found.objects - found.remote_objects)?;
    }
    tier::ensure_totals(&w)?;
    w.commit()?;
    Ok(found)
}

fn check_meta(r: &ReadTransaction, seq: u64) -> Result<()> {
    let m = r.open_table(META)?;
    for item in m.iter()? {
        let (k, v) = item?;
        match meta_fate(k.value()) {
            Some(Fate::Kept | Fate::Rebuilt) => {}
            None => {
                let why = refuse(format!("meta key {:?}", k.value()));
                return Err(NotOurs::error(why.to_string()));
            }
            Some(Fate::Emptied) => return Err(refuse(format!("meta key {:?}", k.value()))),
        }
        // Counters only ever counted up from 0. One near the top would refuse the project's
        // next write or swap.
        if v.value() > MAX_SEQ_BUMP {
            return Err(refuse(format!("meta {} is {}", k.value(), v.value())));
        }
    }
    let get = |k: &str| -> Result<Option<u64>> { Ok(m.get(k)?.map(|v| v.value())) };
    // No stamp would read as layout 1, and the open would run that migration.
    match get("layout")? {
        Some(v) if (LAYOUT_V4..=LAYOUT).contains(&v) => {}
        v => return Err(refuse(format!("layout {v:?}"))),
    }
    let held = get(SWAP_SEQ)?.unwrap_or(0);
    if held != seq {
        return Err(refuse(format!(
            "holds swap sequence {held}, its record says {seq}"
        )));
    }
    Ok(())
}

/// Every object against its manifest, key state and sent rows, and every row of those tables
/// against an object. Returns the counts and the parts' sealed bytes.
fn check_objects(r: &ReadTransaction, buckets: &HashSet<String>) -> Result<(CheckedCopy, u64)> {
    let (objects, manifests) = (r.open_table(OBJECTS)?, r.open_table(MANIFESTS)?);
    let (states, sent_rows) = (r.open_table(KEY_STATE)?, r.open_table(BACKUP_SENT)?);
    let seg_rows = r.open_table(SEGMENT_SENT)?;
    let last_change = r
        .open_table(META)?
        .get(CHANGE_SEQ)?
        .map_or(0, |v| v.value());
    let mut found = CheckedCopy::default();
    let mut sealed = 0u64;
    let (mut segments_seen, mut files_seen) = (HashSet::new(), HashSet::new());
    let (mut remote_ids, mut remote_copies) = (BTreeSet::new(), BTreeSet::new());
    for item in objects.iter()? {
        let (k, meta) = item?;
        let k = k.value();
        let (bucket, key) =
            split_obj_key(k).ok_or_else(|| refuse("an object key that is not bucket/key"))?;
        validate_key(key)?;
        let bad = |why: &str| refuse(format!("{bucket}/{key:?}: {why}"));
        if !buckets.contains(bucket) {
            return Err(bad("no such bucket"));
        }
        let meta: ObjectMeta = parsed(Some(meta.value()), || bad("metadata does not parse"))?;
        // Echoed as response headers.
        let headers = [
            Some(&meta.etag),
            Some(&meta.content_type),
            meta.cache_control.as_ref(),
        ];
        if meta.key != key
            || headers
                .iter()
                .flatten()
                .any(|h| h.contains(|c: char| c.is_control() && c != '\t'))
        {
            return Err(bad("metadata is not this key's"));
        }
        // Vouched for as the rest of the row is, by the copy's own hash: here only its form.
        let sha = meta.sha256.as_deref();
        if sha.is_some_and(|h| {
            h.len() != 64 || !h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            return Err(bad("its SHA-256 is not one"));
        }
        let manifest = manifests.get(k)?;
        let segments: Vec<SegRef> =
            parsed(manifest.as_ref().map(|v| v.value()), || bad("no manifest"))?;
        if segments.is_empty() {
            return Err(bad("no manifest"));
        }
        let size = segments.iter().try_fold(0u64, |n, s| n.checked_add(s.size));
        if size != Some(meta.size) {
            return Err(bad("segments don't add up to its size"));
        }
        let state = states.get(k)?;
        let state: KeyState = parsed(state.as_ref().map(|v| v.value()), || bad("no key state"))?;
        if !state.is_settled() || state.born > state.change || state.change > last_change {
            return Err(bad("key state no copy holds"));
        }
        for s in &segments {
            check_id(&s.id)?;
            if !segments_seen.insert(s.id.clone()) {
                return Err(bad("names a segment twice, or another object's"));
            }
        }
        found.objects += 1;
        let remote = segments.iter().filter(|s| s.remote.is_some()).count();
        if remote > 0 {
            if remote != segments.len() || sent_rows.get(k)?.is_some() {
                return Err(bad("part local, part slow"));
            }
            for s in &segments {
                let copies = s.remote.iter().flat_map(|p| &p.copies);
                remote_ids.insert(s.id.clone());
                let before = remote_copies.len();
                remote_copies.extend(
                    copies
                        .clone()
                        .map(|c| (c.target.clone(), c.object_id.clone())),
                );
                let n = copies.count();
                if n == 0 || remote_copies.len() - before != n {
                    return Err(bad("no slow copy, or another segment's"));
                }
            }
            found.remote_objects += 1;
            continue;
        }
        let sent = sent_rows.get(k)?;
        let sent: SentRow = parsed(sent.as_ref().map(|v| v.value()), || bad("no sent version"))?;
        if !sent.meta.same_version(&meta)
            || sent.manifest != segments
            || sent.change != state.change
        {
            return Err(bad("not its sent version"));
        }
        for (pos, s) in segments.iter().enumerate() {
            let row = seg_rows.get(s.id.as_str())?;
            let row: SegmentSentRow = parsed(row.as_ref().map(|v| v.value()), || {
                bad("a segment with no sent file")
            })?;
            let owner = Owner {
                bucket: bucket.to_string(),
                key: key.to_string(),
                change: sent.change,
                first: pos == 0,
            };
            if row.owner != owner || row.sent.data_size != s.size {
                return Err(bad("a segment whose sent file is another's"));
            }
            if !files_seen.insert(row.sent.file_id) {
                return Err(bad("two segments in one sent file"));
            }
            found.parts += 1;
            let add = |a: u64, b: u64| a.checked_add(b).ok_or_else(|| bad("sizes overflow"));
            found.part_bytes = add(found.part_bytes, s.size)?;
            sealed = add(sealed, row.sent.sealed_size)?;
        }
    }
    let extra = manifests.len()? != found.objects
        || states.len()? != found.objects
        || sent_rows.len()? != found.objects - found.remote_objects
        || seg_rows.len()? != found.parts;
    if extra {
        return Err(refuse("rows that belong to no object"));
    }
    for t in [REMOTE_PENDING, REMOTE_GARBAGE] {
        for item in r.open_table(t)?.iter()? {
            let raw = item?.1;
            if remote_gc::row_copies(raw.value(), t.name() == REMOTE_GARBAGE.name()).is_none() {
                let why = refuse(format!("a row of {} does not parse", t.name()));
                return Err(NotOurs::if_whole(raw.value(), why));
            }
        }
    }
    check_remote_rows(r, &remote_ids, &remote_copies)?;
    Ok((found, sealed))
}

impl Index {
    /// The live objects naming any segment of `ids`, in key order. A full scan.
    pub fn objects_naming(&self, ids: &HashSet<String>) -> Result<Vec<NamedObject>> {
        let r = self.db.begin_read()?;
        let objects = r.open_table(OBJECTS)?;
        let mut out = Vec::new();
        for item in r.open_table(MANIFESTS)?.iter()? {
            let (k, v) = item?;
            let (Some((bucket, key)), Some(segments)) =
                (split_obj_key(k.value()), segments_of(v.value()))
            else {
                continue;
            };
            if !segments.iter().any(|s| ids.contains(&s.id)) {
                continue;
            }
            out.push(NamedObject {
                bucket: bucket.to_string(),
                key: key.to_string(),
                size: objects
                    .get(k.value())?
                    .and_then(|m| serde_json::from_slice::<ObjectMeta>(m.value()).ok())
                    .map_or(0, |m| m.size),
            });
        }
        Ok(out)
    }

    /// Make this restored index a new incarnation's: what it says is off-host was sealed under a
    /// deleted project's data key, which nothing can open once its record is gone. Every sent
    /// and slow-tier row goes, every local object is queued to be sent again, and slow-tier
    /// objects, unreadable now, are dropped and returned. Their remote bytes are the deleted
    /// project's to delete, already queued by its teardown.
    pub fn adopt_as_new_project(&self) -> Result<Vec<NamedObject>> {
        let ids = {
            let r = self.db.begin_read()?;
            let mut ids = HashSet::new();
            for item in r.open_table(REMOTE_LIVE)?.iter()? {
                ids.insert(item?.0.value().to_string());
            }
            ids
        };
        let lost = self.objects_naming(&ids)?;
        self.write(|w| {
            {
                let (mut objects, mut manifests) =
                    (w.open_table(OBJECTS)?, w.open_table(MANIFESTS)?);
                for o in &lost {
                    let k = obj_key(&o.bucket, &o.key);
                    objects.remove(k.as_slice())?;
                    manifests.remove(k.as_slice())?;
                }
                w.open_table(REMOTE_PENDING)?.retain(|_, _| false)?;
                w.open_table(REMOTE_GARBAGE)?.retain(|_, _| false)?;
                w.open_table(BACKUP_SENT)?.retain(|_, _| false)?;
                w.open_table(SEGMENT_SENT)?.retain(|_, _| false)?;
                w.open_table(BACKUP_UNNAMED)?.retain(|_, _| false)?;
                let mut m = w.open_table(META)?;
                for k in tier::TOTALS_META {
                    m.remove(k)?;
                }
                m.insert(NAMED_BYTES, 0)?;
                m.insert(NAMED_FILES, 0)?;
                m.remove(COPIED_SEQ)?;
            }
            queue_all(w)?;
            tier::ensure_totals(w)
        })?;
        Ok(lost)
    }
}
