//! Per-tier totals, the move queue and the set of live remote ids. All are derived from the live objects and kept in
//! step with them in the same transaction — [`replace_object`] is the one place a live
//! object's row changes — so quota and billing read counters and the mover reads a queue,
//! never a scan of the index or a LIST at a provider.
//!
//! An object's contribution is computed from its stored rows by one function for both the
//! running update and a full recount, so the two agree exactly even on a row that doesn't
//! parse (an unreadable manifest counts nothing; unreadable metadata counts as standard).

use super::*;

/// Present once the totals below describe this index. An index from before the slow tier
/// has none; [`ensure_totals`] recounts it once, on open.
const TOTALS_MARKER: &str = "tier.totals";
const LOCAL_BYTES: &str = "tier.local_bytes";
const SLOW_BYTES: &str = "tier.slow_bytes";
const SLOW_PENDING_BYTES: &str = "tier.slow_pending_bytes";
const SLOW_OBJECTS: &str = "tier.slow_objects";
const SLOW_PENDING_OBJECTS: &str = "tier.slow_pending_objects";
/// Every `meta` key the totals keep: what [`ensure_totals`] rebuilds when the marker is
/// absent.
pub(super) const TOTALS_META: [&str; 6] = [
    TOTALS_MARKER,
    LOCAL_BYTES,
    SLOW_BYTES,
    SLOW_PENDING_BYTES,
    SLOW_OBJECTS,
    SLOW_PENDING_OBJECTS,
];

impl Index {
    pub fn tier_usage(&self) -> Result<TierUsage> {
        let r = self.db.begin_read()?;
        read_totals(&r.open_table(META)?)
    }

    /// Up to `limit` queued moves in `bucket \0 key` order, after `start_after` (so a job
    /// the mover keeps failing can't starve the ones behind it).
    pub fn next_to_move(
        &self,
        start_after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<MoveJob>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(TO_MOVE)?;
        // The smallest key above `bucket \0 key` is that key plus a NUL.
        let lo = start_after.map_or_else(Vec::new, |(b, k)| [obj_key(b, k), vec![0]].concat());
        let mut out = Vec::new();
        for item in t.range(lo.as_slice()..)?.take(limit) {
            let (k, v) = item?;
            let k = k.value();
            let Some(nul) = k.iter().position(|&b| b == 0) else {
                continue;
            };
            let (Ok(bucket), Ok(key)) = (
                std::str::from_utf8(&k[..nul]),
                std::str::from_utf8(&k[nul + 1..]),
            ) else {
                continue;
            };
            let Some(segments) = segments_of(v.value()) else {
                continue;
            };
            out.push(MoveJob {
                bucket: bucket.to_string(),
                key: key.to_string(),
                segments,
            });
        }
        Ok(out)
    }

    /// The totals and move queue as a full recount would rebuild them, read without
    /// changing anything — what the running values must always equal.
    #[cfg(test)]
    pub fn recount_tiers(&self) -> Result<Derived> {
        let r = self.db.begin_read()?;
        recount(&r.open_table(OBJECTS)?, &r.open_table(MANIFESTS)?)
    }

    /// The live remote ids as stored.
    #[cfg(test)]
    pub fn remote_live(&self) -> Result<Vec<String>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(REMOTE_LIVE)?.iter()? {
            out.push(item?.0.value().to_string());
        }
        Ok(out)
    }

    /// The move queue's rows as stored.
    #[cfg(test)]
    pub fn move_queue(&self) -> Result<Queue> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(TO_MOVE)?.iter()? {
            let (k, v) = item?;
            out.push((
                k.value().to_vec(),
                segments_of(v.value()).unwrap_or_default(),
            ));
        }
        Ok(out)
    }

    /// Make this index look like one written before the slow tier (no totals, no marker,
    /// no queue), as the open-time recount meets it.
    #[cfg(test)]
    pub fn forget_tier_totals(&self) -> Result<()> {
        self.write(|w| {
            let mut m = w.open_table(META)?;
            for k in TOTALS_META {
                m.remove(k)?;
            }
            w.open_table(TO_MOVE)?.retain(|_, _| false)?;
            w.open_table(REMOTE_LIVE)?.retain(|_, _| false)?;
            Ok(())
        })
    }
}

/// The one place a live object's row changes: set (or with `None`, remove) the object at
/// `k`, moving the tier totals by the difference, queueing or dequeuing it for the
/// mover, keeping [`REMOTE_LIVE`], and keeping the off-host backup state
/// ([`track`](super::backup::track)). Returns the segments the old manifest named, for the
/// caller to retire (or, for a move, to hold until a backup). The caller must not hold
/// `objects`, `manifests`, `to_move`, `remote_live`, `meta` or any backup table open.
pub(super) fn replace_object(
    w: &WriteTransaction,
    k: &[u8],
    new: Option<(&ObjectMeta, &[SegRef])>,
) -> Result<Vec<SegRef>> {
    let (old_meta, old_manifest) = {
        let mut objects = w.open_table(OBJECTS)?;
        let mut manifests = w.open_table(MANIFESTS)?;
        let owned = |v: Option<redb::AccessGuard<&[u8]>>| v.map(|v| v.value().to_vec());
        match new {
            Some((meta, segments)) => (
                owned(objects.insert(k, json(meta).as_slice())?),
                owned(manifests.insert(k, json(segments).as_slice())?),
            ),
            None => (owned(objects.remove(k)?), owned(manifests.remove(k)?)),
        }
    };
    let old = old_manifest.as_deref().and_then(segments_of);
    let mut totals = {
        let meta = w.open_table(META)?;
        read_totals(&meta)?
    };
    if let Some(segments) = &old {
        sub(&mut totals, &tally(class_of(old_meta.as_deref()), segments));
    }
    let mut queue = w.open_table(TO_MOVE)?;
    match new {
        Some((meta, segments)) => {
            add(&mut totals, &tally(meta.storage_class, segments));
            match queue_entry(meta.storage_class, segments) {
                Some(local) => queue.insert(k, json(&local).as_slice())?,
                None => queue.remove(k)?,
            };
        }
        None => {
            queue.remove(k)?;
        }
    }
    drop(queue);
    let mut live = w.open_table(REMOTE_LIVE)?;
    for s in old.iter().flatten().filter(|s| s.remote.is_some()) {
        live.remove(s.id.as_str())?;
    }
    for s in new.into_iter().flat_map(|(_, segs)| segs) {
        if s.remote.is_some() {
            live.insert(s.id.as_str(), ())?;
        }
    }
    drop(live);
    write_totals(w, &totals)?;
    super::backup::track(w, k, new)?;
    Ok(old.unwrap_or_default())
}

/// On open: an index without the totals marker (written before the slow tier) gets its
/// totals, move queue and live remote ids from one pass over the live objects, in the open transaction.
pub(super) fn ensure_totals(w: &WriteTransaction) -> Result<()> {
    if w.open_table(META)?.get(TOTALS_MARKER)?.is_some() {
        return Ok(());
    }
    let d = recount(&w.open_table(OBJECTS)?, &w.open_table(MANIFESTS)?)?;
    let mut t = w.open_table(TO_MOVE)?;
    t.retain(|_, _| false)?;
    for (k, local) in d.queue {
        t.insert(k.as_slice(), json(&local).as_slice())?;
    }
    drop(t);
    let mut live = w.open_table(REMOTE_LIVE)?;
    live.retain(|_, _| false)?;
    for id in &d.remote_live {
        live.insert(id.as_str(), ())?;
    }
    drop(live);
    write_totals(w, &d.totals)?;
    w.open_table(META)?.insert(TOTALS_MARKER, 1)?;
    Ok(())
}

pub(crate) type Queue = Vec<(Vec<u8>, Vec<SegRef>)>;

/// Everything derived from the live objects, as one recount builds it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Derived {
    pub totals: TierUsage,
    pub queue: Queue,
    /// Sorted, as the table iterates.
    pub remote_live: Vec<String>,
}

fn recount(
    objects: &impl ReadableTable<&'static [u8], &'static [u8]>,
    manifests: &impl ReadableTable<&'static [u8], &'static [u8]>,
) -> Result<Derived> {
    let mut totals = TierUsage::default();
    let mut queue = Vec::new();
    let mut remote_live = Vec::new();
    for item in manifests.iter()? {
        let (k, v) = item?;
        let Some(segments) = segments_of(v.value()) else {
            continue;
        };
        let meta = objects.get(k.value())?;
        let class = class_of(meta.as_ref().map(|m| m.value()));
        add(&mut totals, &tally(class, &segments));
        if let Some(local) = queue_entry(class, &segments) {
            queue.push((k.value().to_vec(), local));
        }
        remote_live.extend(
            segments
                .into_iter()
                .filter(|s| s.remote.is_some())
                .map(|s| s.id),
        );
    }
    remote_live.sort_unstable();
    remote_live.dedup();
    Ok(Derived {
        totals,
        queue,
        remote_live,
    })
}

pub(super) fn segments_of(manifest: &[u8]) -> Option<Vec<SegRef>> {
    serde_json::from_slice(manifest).ok()
}

fn class_of(meta: Option<&[u8]>) -> StorageClass {
    meta.and_then(|m| serde_json::from_slice::<ObjectMeta>(m).ok())
        .map_or(StorageClass::Standard, |m| m.storage_class)
}

/// One live object's share of the totals.
fn tally(class: StorageClass, segments: &[SegRef]) -> TierUsage {
    let mut t = TierUsage::default();
    let mut has_local = false;
    for s in segments {
        if s.remote.is_some() {
            t.slow_bytes += s.size;
        } else {
            t.local_bytes += s.size;
            has_local = true;
        }
    }
    if class == StorageClass::StandardIa {
        t.slow_objects = 1;
        if has_local {
            t.slow_pending_objects = 1;
            t.slow_pending_bytes = t.local_bytes;
        }
    }
    t
}

/// The local segments of a slow-class object still on local disk: what the mover must
/// take. `None` for a standard object or one already remote.
fn queue_entry(class: StorageClass, segments: &[SegRef]) -> Option<Vec<SegRef>> {
    let local: Vec<SegRef> = segments
        .iter()
        .filter(|s| s.remote.is_none())
        .cloned()
        .collect();
    (class == StorageClass::StandardIa && !local.is_empty()).then_some(local)
}

fn fields(t: &mut TierUsage) -> [(&'static str, &mut u64); 5] {
    [
        (LOCAL_BYTES, &mut t.local_bytes),
        (SLOW_BYTES, &mut t.slow_bytes),
        (SLOW_PENDING_BYTES, &mut t.slow_pending_bytes),
        (SLOW_OBJECTS, &mut t.slow_objects),
        (SLOW_PENDING_OBJECTS, &mut t.slow_pending_objects),
    ]
}

pub(super) fn read_totals(meta: &impl ReadableTable<&'static str, u64>) -> Result<TierUsage> {
    let mut t = TierUsage::default();
    for (k, v) in fields(&mut t) {
        *v = meta.get(k)?.map_or(0, |g| g.value());
    }
    Ok(t)
}

fn write_totals(w: &WriteTransaction, t: &TierUsage) -> Result<()> {
    let mut meta = w.open_table(META)?;
    let mut t = *t;
    for (k, v) in fields(&mut t) {
        meta.insert(k, *v)?;
    }
    Ok(())
}

fn add(t: &mut TierUsage, d: &TierUsage) {
    let mut d = *d;
    for ((_, a), (_, b)) in fields(t).into_iter().zip(fields(&mut d)) {
        *a += *b;
    }
}

/// The totals only ever lose what an earlier [`add`] gave them; going below zero is a bug
/// in that bookkeeping, loud in tests and clamped (never a wrap to 2^64) in production.
fn sub(t: &mut TierUsage, d: &TierUsage) {
    let mut d = *d;
    for ((k, a), (_, b)) in fields(t).into_iter().zip(fields(&mut d)) {
        debug_assert!(*a >= *b, "tier total {k} would go below zero");
        *a = a.saturating_sub(*b);
    }
}
