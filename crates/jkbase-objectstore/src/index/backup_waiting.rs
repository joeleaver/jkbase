//! What waits to go off-host, and since when: read by the owner's view of its backups and the
//! operator's daily report, so nobody finds out only at a restore. The rows are `backup`'s; a
//! tenant can ask for these as often as it likes, so each call reads a bounded number of them.

use super::backup::*;
use super::*;
use crate::store::{
    BackupStanding, OverdueFiles, WaitingFile, WaitingFiles, WaitingPage, now_secs,
};
use std::ops::Bound;

/// Queue rows [`Index::waiting_files`] looks for the oldest among.
const OLDEST_AMONG: usize = 64;

/// A cursor is a queue key in hex: a place number, a bucket and a key.
const MAX_CURSOR: usize = 2 * (21 + 64 + 1024);

fn encode_cursor(q: &[u8]) -> String {
    q.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_cursor(c: &str) -> Option<Vec<u8>> {
    if c.len() > MAX_CURSOR || !c.len().is_multiple_of(2) || !c.is_ascii() {
        return None;
    }
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let q: Option<Vec<u8>> = c
        .as_bytes()
        .chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect();
    q.filter(|q| split_queue_key(q).is_some())
}

/// The state behind a queue key. `None` for a row this code never wrote: passed over, as the
/// sender does.
fn queued<'a>(
    ks: &impl ReadableTable<&'static [u8], &'static [u8]>,
    q: &'a [u8],
) -> Result<Option<(&'a [u8], KeyState)>> {
    let Some((_, k)) = split_queue_key(q) else {
        return Ok(None);
    };
    let state = ks
        .get(k)?
        .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok());
    Ok(state.map(|s| (k, s)))
}

/// On the first open of a layout-4 index: every key whose live version is off-host nowhere
/// waits from now, a queued one at its size. How long it already had is not known, and none
/// may look older than it is known to be.
pub(super) fn date_queue(w: &WriteTransaction) -> Result<()> {
    let (now, mut bytes) = (now_secs(), 0u64);
    let mut ks = w.open_table(KEY_STATE)?;
    let objects = w.open_table(OBJECTS)?;
    for item in w.open_table(BACKUP_QUEUE)?.iter()? {
        let (q, _) = item?;
        let Some((k, state)) = queued(&ks, q.value())? else {
            continue;
        };
        let size = objects
            .get(k)?
            .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok())
            .map_or(0, |m| m.size);
        let dated = KeyState {
            waiting_unix: Some(now),
            queued_bytes: size,
            ..state
        };
        ks.insert(k, json(&dated).as_slice())?;
        bytes = bytes.saturating_add(size);
    }
    // The mover's: slow-class ones still local, never queued but for an empty one. That one
    // may also have been sent already, and then waits for nothing.
    let sent = w.open_table(BACKUP_SENT)?;
    let manifests = w.open_table(MANIFESTS)?;
    for item in w.open_table(TO_MOVE)?.iter()? {
        let (k, _) = item?;
        let k = k.value();
        let state = ks
            .get(k)?
            .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok());
        let Some(state) = state.filter(|s| s.waiting_unix.is_none()) else {
            continue;
        };
        let row = sent
            .get(k)?
            .and_then(|v| serde_json::from_slice::<SentRow>(v.value()).ok());
        let live = (
            objects
                .get(k)?
                .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok()),
            manifests.get(k)?.and_then(|v| segments_of(v.value())),
        );
        if row.is_some_and(|s| live == (Some(s.meta), Some(s.manifest))) {
            continue;
        }
        let dated = KeyState {
            waiting_unix: Some(now),
            ..state
        };
        ks.insert(k, json(&dated).as_slice())?;
    }
    w.open_table(META)?.insert(WAITING_BYTES, bytes)?;
    Ok(())
}

fn counter(r: &redb::ReadTransaction, name: &str) -> Result<u64> {
    Ok(r.open_table(META)?.get(name)?.map_or(0, |v| v.value()))
}

fn waiting_files(r: &redb::ReadTransaction) -> Result<WaitingFiles> {
    let (queue, ks) = (r.open_table(BACKUP_QUEUE)?, r.open_table(KEY_STATE)?);
    let mut since_unix = None;
    for item in queue.iter()?.take(OLDEST_AMONG) {
        let since = queued(&ks, item?.0.value())?.and_then(|(_, s)| s.waiting_unix);
        since_unix = [since_unix, since].into_iter().flatten().min();
    }
    Ok(WaitingFiles {
        files: queue.len()?,
        bytes: counter(r, WAITING_BYTES)?,
        since_unix,
        unreadable: counter(r, UNREADABLE_FILES)?,
    })
}

impl Index {
    /// How much is queued, and since about when. O(1): the longest waiting are first in the
    /// queue but for a key that spent time in the slow class, or whose file the provider lost.
    pub fn waiting_files(&self) -> Result<WaitingFiles> {
        waiting_files(&self.db.begin_read()?)
    }

    /// What waits, what the slow tier holds, and what the last copy held, all as of one
    /// instant. O(1).
    pub fn backup_standing(&self) -> Result<BackupStanding> {
        let r = self.db.begin_read()?;
        let m = r.open_table(META)?;
        let (copy_seq, copied_seq) = super::backup_copy::copy_seqs(&m)?;
        Ok(BackupStanding {
            waiting: waiting_files(&r)?,
            tier: super::tier::read_totals(&m)?,
            copy_seq,
            copied_seq,
        })
    }

    /// Up to `limit` queued live versions after `cursor` (a page's `next`), first to be sent
    /// first. One overwritten meanwhile keeps its place, so paging neither skips nor repeats it.
    pub fn waiting_page(&self, cursor: Option<&str>, limit: usize) -> Result<WaitingPage> {
        let after = match cursor {
            None => None,
            Some(c) => Some(
                decode_cursor(c)
                    .ok_or_else(|| ObjectError::InvalidArgument("not a page's cursor".into()))?,
            ),
        };
        let from = after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let r = self.db.begin_read()?;
        let (ks, sent) = (r.open_table(KEY_STATE)?, r.open_table(BACKUP_SENT)?);
        let mut page = WaitingPage::default();
        let mut rows = r
            .open_table(BACKUP_QUEUE)?
            .range::<&[u8]>((from, Bound::Unbounded))?;
        let mut last = None;
        for item in rows.by_ref().take(limit.max(1)) {
            let (q, _) = item?;
            last = Some(encode_cursor(q.value()));
            let Some((k, state)) = queued(&ks, q.value())? else {
                continue;
            };
            let Some((bucket, key)) = split_obj_key(k) else {
                continue;
            };
            page.files.push(WaitingFile {
                bucket: bucket.to_string(),
                key: key.to_string(),
                bytes: state.queued_bytes,
                since_unix: state.waiting_unix,
                older_sent: sent.get(k)?.is_some(),
                unreadable: state.unreadable_unix.is_some(),
                altered: state.altered,
            });
        }
        if rows.next().transpose()?.is_some() {
            page.next = last;
        }
        Ok(page)
    }

    /// The queued files whose wait `overdue` says is too long, among the first `limit` queued, and
    /// all marked ones. O(queue) while any are marked.
    pub fn overdue_files(
        &self,
        overdue: impl Fn(Option<u64>) -> bool,
        limit: usize,
    ) -> Result<OverdueFiles> {
        let r = self.db.begin_read()?;
        let (queue, ks) = (r.open_table(BACKUP_QUEUE)?, r.open_table(KEY_STATE)?);
        let marked = counter(&r, UNREADABLE_FILES)?;
        let mut altered = 0;
        if marked > 0 {
            for item in queue.iter()? {
                let (q, _) = item?;
                let state = queued(&ks, q.value())?;
                altered += u64::from(state.is_some_and(|(_, s)| s.altered));
            }
        }
        let mut out = OverdueFiles {
            all_read: queue.len()? <= limit as u64,
            unreadable: marked.saturating_sub(altered),
            altered,
            ..OverdueFiles::default()
        };
        for item in queue.iter()?.take(limit) {
            let (q, _) = item?;
            let Some((_, state)) = queued(&ks, q.value())? else {
                continue;
            };
            if overdue(state.waiting_unix) {
                out.files += 1;
                out.bytes = out.bytes.saturating_add(state.queued_bytes);
                out.since_unix = [out.since_unix, state.waiting_unix]
                    .into_iter()
                    .flatten()
                    .min();
            }
        }
        Ok(out)
    }

    /// Make this index look like one of layout 4: no key says since when it waits.
    #[cfg(test)]
    pub fn forget_waits(&self) -> Result<()> {
        self.write(|w| {
            let mut ks = w.open_table(KEY_STATE)?;
            let mut rows = Vec::new();
            for item in ks.iter()? {
                let (k, v) = item?;
                let mut row: serde_json::Value = serde_json::from_slice(v.value()).unwrap();
                let fields = row.as_object_mut().unwrap();
                fields.remove("waiting_unix");
                fields.remove("queued_bytes");
                rows.push((k.value().to_vec(), row.to_string()));
            }
            for (k, row) in rows {
                ks.insert(k.as_slice(), row.as_bytes())?;
            }
            let mut m = w.open_table(META)?;
            m.remove(WAITING_BYTES)?;
            m.insert("layout", LAYOUT_V4)?;
            Ok(())
        })
    }
}
