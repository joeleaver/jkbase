//! The off-host backup state of local files, kept in step with every live-row change by
//! [`track`], which [`replace_object`] calls in the same transaction:
//!
//! - `key_state` numbers each key's current incarnation (`born`) and version (`change`)
//!   from `backup.change_seq`, which every live-row change bumps. A delete removes it, so
//!   a recreated key is born later than any send of its old self, and
//!   [`Index::mark_sent`] can refuse to bring an old version back.
//! - `backup_queue` holds the keys whose live version is still to send: all local,
//!   standard-class or empty, and not the one already sent. A slow-class object with bytes
//!   is never sent: the slow tier is its off-host copy (it reaches it by the mover), and
//!   remote storage is never backed up. An empty one is: it costs one seal's bytes, and
//!   until the mover takes it (or forever, on a host with no slow tier) nothing else holds
//!   its key and metadata off-host, so a restore would lose it.
//! - A key keeps its queue place from the change it began waiting (`queued_at`), not its
//!   latest one: under a standing backlog, a key overwritten faster than the backlog drains
//!   would otherwise never reach the front. The sender sends whatever is live at its turn.
//! - `waiting_unix` says when that wait began, by the clock: since then some version of the
//!   key has been off-host nowhere. Overwrites keep it, or an object overwritten every hour
//!   and never sent would look an hour old for good; so does a slow-class version waiting
//!   for the mover. It ends with the live version off-host, or the key. A clock set back
//!   pulls it back too, so it is never later than the last change's own time.
//! - `unreadable_unix` marks a queued version whose bytes this server couldn't read from its own
//!   disk when it last tried ([`Index::note_unreadable`]), or read as others than were stored
//!   (`altered`), so the sender can pass over it. It stays queued: it is backed up nowhere. Any
//!   change to the key ends the mark, as does a send.
//! - `md5` in `segment_sent` is of the bytes read for the upload, so a send resumed later is still
//!   told from what was stored ([`Index::mark_sent`]) without reading them again. `checked` in
//!   `backup_sent` says that it was.
//! - `backup_sent` names the newest version of a key whose every segment is off-host, and
//!   `segment_sent` the file holding each such segment. That version stays named until a
//!   newer one is, so a key overwritten faster than it uploads still has one backed up.
//!   A delete, or a swap to remote, unnames it. So does nothing else: a standard version
//!   overwritten as slow class stays named while the slow bytes wait locally, until their
//!   swap.
//! - Unnamed files go to `backup_unnamed`, the outbox the server's ledger drains: their
//!   bytes stay at the provider, locked, and still count against the tenant's limit.
//!   `backup.named_bytes` counts what the named rows' files hold, `backup.named_files` the
//!   named versions.
//!
//! Segment ids are unique per version (a server-side copy writes new ones, `store/copy.rs`),
//! so one key's rows alone can name a segment. [`Index::restore_local`] reuses the ids of a
//! slow object it brings back, which for an empty one may have been sent: the swap that made
//! it remote unnamed that send's files (or, for a send never named, `settle_uploads` does),
//! so the reused id starts with
//! no `segment_sent` row.

use super::*;
use crate::store::{SentSegment, UnnamedSegment, now_secs};

/// `meta` key: the number of the last live-row change. Only ever grows.
pub(super) const CHANGE_SEQ: &str = "backup.change_seq";
/// `meta` keys: sealed bytes, and versions, that `backup_sent` rows name.
pub(super) const NAMED_BYTES: &str = "backup.named_bytes";
pub(super) const NAMED_FILES: &str = "backup.named_files";
/// `meta` key: plaintext bytes of the live versions queued. Their number is the queue's length.
pub(super) const WAITING_BYTES: &str = "backup.waiting_bytes";
/// `meta` key: how many of the queued are marked unreadable. No row while none are.
pub(super) const UNREADABLE_FILES: &str = "backup.unreadable_files";
/// `meta` key: bumped by every change to what an index copy holds or lists, each live-row
/// change and each naming or unnaming, so an unchanged root is told apart in O(1) and its
/// hourly copy skipped. Only ever grows.
pub(super) const COPY_SEQ: &str = "backup.copy_seq";

/// Count one change to what a copy holds (see [`COPY_SEQ`]), in `m`'s transaction.
pub(super) fn bump_copy_seq(m: &mut redb::Table<&'static str, u64>) -> Result<()> {
    let next = m.get(COPY_SEQ)?.map_or(0, |v| v.value()).saturating_add(1);
    m.insert(COPY_SEQ, next)?;
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyState {
    pub(super) born: u64,
    pub(super) change: u64,
    /// The key's queue place, iff its live version waits to be sent: the change since which
    /// some version of it has waited unsent. Overwrites keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) queued_at: Option<u64>,
    /// Unix secs since which some version of the key has been off-host nowhere, iff its live
    /// one is not (module docs): of every queued key, and of a slow-class one still local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) waiting_unix: Option<u64>,
    /// The live version's size iff it is queued, else 0: its share of [`WAITING_BYTES`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) queued_bytes: u64,
    /// Unix secs the sender last failed to read the live version's bytes here, iff it is queued
    /// and the last try did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unreadable_unix: Option<u64>,
    /// Of a marked one: its bytes could be read, but weren't those stored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) altered: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl KeyState {
    /// The state of a key whose live version, made by `change`, is off-host.
    pub(super) fn settled(born: u64, change: u64) -> Self {
        Self {
            born,
            change,
            queued_at: None,
            waiting_unix: None,
            queued_bytes: 0,
            unreadable_unix: None,
            altered: false,
        }
    }

    /// Whether it waits for nothing, as every state in a copy does.
    pub(super) fn is_settled(&self) -> bool {
        *self == Self::settled(self.born, self.change)
    }
}

/// When a wait that began at `since` (`None`: now) began, as far as a clock at `now` can say.
pub(super) fn waiting_from(since: Option<u64>, now: u64) -> Option<u64> {
    Some(since.map_or(now, |t| t.min(now)))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct SentRow {
    pub(super) change: u64,
    pub(super) meta: ObjectMeta,
    pub(super) manifest: Vec<SegRef>,
    /// What was sent is what the file was stored with, as its etag tells. Not said of one it can't
    /// tell of, nor of one sent before this was looked at.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) checked: bool,
}

/// The version a send was for. In the row rather than the key: segment ids alone key the
/// journal, and the owner is only read back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Owner {
    pub(super) bucket: String,
    pub(super) key: String,
    pub(super) change: u64,
    /// The segment is its version's first: it carries the version's file count.
    pub(super) first: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct SendPendingRow {
    pub(super) file_id: String,
    pub(super) since: u64,
    pub(super) sealed_size: u64,
    pub(super) owner: Owner,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct SegmentSentRow {
    pub(super) sent: SentSegment,
    pub(super) sent_unix: u64,
    pub(super) owner: Owner,
    /// MD5 of the segment's bytes as read for the upload, hex. None in rows from before it was
    /// recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) md5: Option<String>,
}

impl SegmentSentRow {
    pub(super) fn md5(&self) -> Option<[u8; 16]> {
        let s = self.md5.as_deref().filter(|s| s.len() == 32)?;
        Some(u128::from_str_radix(s, 16).ok()?.to_be_bytes())
    }
}

/// `{queued_at:020} \0 bucket \0 key`: fixed-width, so numeric order is byte order and the
/// tenant's key after it can't reach into the number.
pub(super) fn queue_key(queued_at: u64, k: &[u8]) -> Vec<u8> {
    [format!("{queued_at:020}").as_bytes(), &[0], k].concat()
}

/// The place and `bucket \0 key` of a queue key; `None` for one this code never wrote.
pub(super) fn split_queue_key(q: &[u8]) -> Option<(u64, &[u8])> {
    let (num, rest) = (q.get(..20)?, q.get(20..)?);
    let (0, k) = rest.split_first().map(|(b, k)| (*b, k))? else {
        return None;
    };
    let change = std::str::from_utf8(num).ok()?.parse().ok()?;
    Some((change, k))
}

/// The two halves of `bucket \0 key`.
pub(super) fn split_obj_key(k: &[u8]) -> Option<(&str, &str)> {
    let nul = k.iter().position(|&b| b == 0)?;
    Some((
        std::str::from_utf8(&k[..nul]).ok()?,
        std::str::from_utf8(&k[nul + 1..]).ok()?,
    ))
}

fn parse<T: serde::de::DeserializeOwned>(v: &[u8]) -> Option<T> {
    serde_json::from_slice(v).ok()
}

pub(super) fn key_state(w: &WriteTransaction, k: &[u8]) -> Result<Option<KeyState>> {
    Ok(w.open_table(KEY_STATE)?
        .get(k)?
        .and_then(|v| parse(v.value())))
}

pub(super) fn sent_row(w: &WriteTransaction, k: &[u8]) -> Result<Option<SentRow>> {
    Ok(w.open_table(BACKUP_SENT)?
        .get(k)?
        .and_then(|v| parse(v.value())))
}

pub(super) fn segment_sent(w: &WriteTransaction, id: &str) -> Result<Option<SegmentSentRow>> {
    Ok(w.open_table(SEGMENT_SENT)?
        .get(id)?
        .and_then(|v| parse(v.value())))
}

fn next_change(w: &WriteTransaction) -> Result<u64> {
    let mut m = w.open_table(META)?;
    let seq = m
        .get(CHANGE_SEQ)?
        .map_or(0, |v| v.value())
        .checked_add(1)
        .ok_or_else(|| ObjectError::Io(std::io::Error::other("change sequence exhausted")))?;
    m.insert(CHANGE_SEQ, seq)?;
    bump_copy_seq(&mut m)?;
    Ok(seq)
}

/// Whether a live version is one the sender takes (module docs). A manifest is all local or
/// all remote; an empty object is one empty segment.
pub(super) fn queueable(meta: &ObjectMeta, segments: &[SegRef]) -> bool {
    let empty = segments.iter().all(|s| s.size == 0);
    (meta.storage_class.is_standard() || empty) && segments.iter().all(|s| s.remote.is_none())
}

/// The backup half of [`replace_object`]: number the change, keep `key_state`, queue or
/// dequeue the key, and unname its sent version once a delete or a swap to remote leaves
/// it no copy to stand in for. The caller must hold no backup table open.
pub(super) fn track(
    w: &WriteTransaction,
    k: &[u8],
    new: Option<(&ObjectMeta, &[SegRef])>,
) -> Result<()> {
    let seq = next_change(w)?;
    let prev = key_state(w, k)?;
    let Some((meta, segments)) = new else {
        set_state(w, k, prev, None)?;
        return unname_sent(w, k);
    };
    let same = sent_row(w, k)?.is_some_and(|s| s.meta.same_version(meta) && s.manifest == segments);
    let remote = segments.iter().any(|s| s.remote.is_some());
    let mut state = KeyState::settled(prev.map_or(seq, |p| p.born), seq);
    if !same && !remote {
        state.waiting_unix = waiting_from(prev.and_then(|p| p.waiting_unix), now_secs());
        if queueable(meta, segments) {
            state.queued_at = Some(prev.and_then(|p| p.queued_at).unwrap_or(seq));
            state.queued_bytes = meta.size;
        }
    }
    set_state(w, k, prev, Some(state))?;
    if remote {
        unname_sent(w, k)?;
    }
    Ok(())
}

/// Replace `k`'s state `old` with `new` (`None`: the key is gone), moving its one queue
/// entry along with `queued_at` and its share of [`WAITING_BYTES`] and [`UNREADABLE_FILES`].
pub(super) fn set_state(
    w: &WriteTransaction,
    k: &[u8],
    old: Option<KeyState>,
    new: Option<KeyState>,
) -> Result<()> {
    let mut queue = w.open_table(BACKUP_QUEUE)?;
    if let Some(at) = old.and_then(|s| s.queued_at) {
        queue.remove(queue_key(at, k).as_slice())?;
    }
    if let Some(at) = new.and_then(|s| s.queued_at) {
        queue.insert(queue_key(at, k).as_slice(), ())?;
    }
    let bytes = |s: Option<KeyState>| s.map_or(0, |s| s.queued_bytes);
    move_waiting(w, WAITING_BYTES, bytes(old), bytes(new))?;
    let unread = |s: Option<KeyState>| u64::from(s.is_some_and(|s| s.unreadable_unix.is_some()));
    move_waiting(w, UNREADABLE_FILES, unread(old), unread(new))?;
    let mut ks = w.open_table(KEY_STATE)?;
    match new {
        Some(s) => {
            ks.insert(k, json(&s).as_slice())?;
        }
        None => {
            ks.remove(k)?;
        }
    }
    Ok(())
}

/// Take `off` from the counter `name` and add `on`, clamped as [`move_named`] is.
fn move_waiting(w: &WriteTransaction, name: &'static str, off: u64, on: u64) -> Result<()> {
    if off == on {
        return Ok(());
    }
    let mut m = w.open_table(META)?;
    let cur = m.get(name)?.map_or(0, |v| v.value());
    debug_assert!(cur >= off, "{name} would go below zero");
    match cur.saturating_sub(off).saturating_add(on) {
        0 => m.remove(name)?,
        n => m.insert(name, n)?,
    };
    Ok(())
}

/// Remove `k`'s sent row, its files to the outbox and its share off the counters.
pub(super) fn unname_sent(w: &WriteTransaction, k: &[u8]) -> Result<()> {
    let Some(row) = w
        .open_table(BACKUP_SENT)?
        .remove(k)?
        .and_then(|v| parse::<SentRow>(v.value()))
    else {
        return Ok(());
    };
    let share = named_share(w, &row.manifest)?;
    move_named(w, share, false)?;
    for s in &row.manifest {
        unname_segment(w, &s.id)?;
    }
    Ok(())
}

/// Name `row` as `k`'s sent version (the caller has unnamed any older one).
pub(super) fn name_sent(w: &WriteTransaction, k: &[u8], row: &SentRow) -> Result<()> {
    w.open_table(BACKUP_SENT)?.insert(k, json(row).as_slice())?;
    let share = named_share(w, &row.manifest)?;
    move_named(w, share, true)
}

/// Sent file `row` of segment `id`, as the ledger counts it.
pub(super) fn unnamed_of(id: &str, row: &SegmentSentRow) -> UnnamedSegment {
    UnnamedSegment {
        segment: id.to_string(),
        sealed_bytes: row.sent.sealed_size,
        files: u64::from(row.owner.first),
        sent_unix: row.sent_unix,
    }
}

/// Move one sent file to the outbox, keyed by its file id. A segment never sent is left
/// alone.
pub(super) fn unname_segment(w: &WriteTransaction, id: &str) -> Result<()> {
    let Some(row) = w
        .open_table(SEGMENT_SENT)?
        .remove(id)?
        .and_then(|v| parse::<SegmentSentRow>(v.value()))
    else {
        return Ok(());
    };
    let out = unnamed_of(id, &row);
    w.open_table(BACKUP_UNNAMED)?
        .insert(row.sent.file_id.as_str(), json(&out).as_slice())?;
    Ok(())
}

/// What a named manifest adds to the counters: its files' sealed bytes, and one version.
/// One function for the running update and the recount, so the two
/// agree exactly.
pub(super) fn named_share(w: &WriteTransaction, manifest: &[SegRef]) -> Result<(u64, u64)> {
    let t = w.open_table(SEGMENT_SENT)?;
    share_of(&t, manifest)
}

fn share_of(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
    manifest: &[SegRef],
) -> Result<(u64, u64)> {
    let mut bytes = 0u64;
    for s in manifest {
        if let Some(row) = t
            .get(s.id.as_str())?
            .and_then(|v| parse::<SegmentSentRow>(v.value()))
        {
            bytes = bytes.saturating_add(row.sent.sealed_size);
        }
    }
    Ok((bytes, 1))
}

/// The counters only ever lose what an earlier add gave them: below zero is a bookkeeping
/// bug, loud in tests and clamped in production (as the tier totals are).
pub(super) fn move_named(
    w: &WriteTransaction,
    (bytes, files): (u64, u64),
    add: bool,
) -> Result<()> {
    let mut m = w.open_table(META)?;
    for (name, d) in [(NAMED_BYTES, bytes), (NAMED_FILES, files)] {
        let cur = m.get(name)?.map_or(0, |v| v.value());
        let next = if add {
            cur.saturating_add(d)
        } else {
            debug_assert!(cur >= d, "{name} would go below zero");
            cur.saturating_sub(d)
        };
        m.insert(name, next)?;
    }
    bump_copy_seq(&mut m)
}

/// On the first open of a layout-3 (or older) index: number every live key with one fresh
/// change and queue every local standard object, in the open transaction. No version of an
/// older index was ever sent, so every one is queued, waiting from now: how long it has is
/// not known.
pub(super) fn queue_all(w: &WriteTransaction) -> Result<()> {
    let (seq, now) = (next_change(w)?, now_secs());
    let mut bytes = 0u64;
    let mut ks = w.open_table(KEY_STATE)?;
    let mut queue = w.open_table(BACKUP_QUEUE)?;
    ks.retain(|_, _| false)?;
    queue.retain(|_, _| false)?;
    let objects = w.open_table(OBJECTS)?;
    let manifests = w.open_table(MANIFESTS)?;
    for item in objects.iter()? {
        let (k, meta) = item?;
        let k = k.value();
        let meta = parse::<ObjectMeta>(meta.value());
        let segments = manifests.get(k)?.and_then(|v| segments_of(v.value()));
        let mut state = KeyState::settled(seq, seq);
        if let (Some(m), Some(s)) = (meta, segments) {
            if s.iter().all(|s| s.remote.is_none()) {
                state.waiting_unix = Some(now);
            }
            if queueable(&m, &s) {
                state.queued_at = Some(seq);
                state.queued_bytes = m.size;
                bytes = bytes.saturating_add(m.size);
                queue.insert(queue_key(seq, k).as_slice(), ())?;
            }
        }
        ks.insert(k, json(&state).as_slice())?;
    }
    let mut m = w.open_table(META)?;
    m.insert(WAITING_BYTES, bytes)?;
    m.remove(UNREADABLE_FILES)?;
    Ok(())
}

/// The backup state as a full recount derives it from the live and sent rows.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BackupDerived {
    pub named_bytes: u64,
    pub named_files: u64,
    pub waiting_bytes: u64,
    /// Marked by their rows, or by the counter: a mark is the sender's word, not derivable.
    pub unreadable: u64,
    /// Queue keys, sorted.
    pub queue: Vec<Vec<u8>>,
    /// Keys with a `key_state` row, sorted: whether it holds a queue place, the size it
    /// queued with, and whether it says since when it waits.
    pub keys: Vec<(Vec<u8>, bool, u64, bool)>,
}

#[cfg(test)]
impl Index {
    /// What the running backup state must always equal, and what it is.
    pub fn backup_recount(&self) -> Result<(BackupDerived, BackupDerived)> {
        let r = self.db.begin_read()?;
        let (objects, manifests) = (r.open_table(OBJECTS)?, r.open_table(MANIFESTS)?);
        let (ks, sent) = (r.open_table(KEY_STATE)?, r.open_table(BACKUP_SENT)?);
        let seg_sent = r.open_table(SEGMENT_SENT)?;
        let mut want = BackupDerived {
            named_bytes: 0,
            named_files: 0,
            waiting_bytes: 0,
            unreadable: 0,
            queue: Vec::new(),
            keys: Vec::new(),
        };
        for item in sent.iter()? {
            let row: SentRow = parse(item?.1.value()).expect("sent rows parse");
            let (b, f) = share_of(&seg_sent, &row.manifest)?;
            want.named_bytes += b;
            want.named_files += f;
        }
        for item in objects.iter()? {
            let (k, meta) = item?;
            let k = k.value();
            let meta: ObjectMeta = parse(meta.value()).expect("meta parses");
            let segments = segments_of(manifests.get(k)?.unwrap().value()).unwrap();
            let state: KeyState = parse(ks.get(k)?.expect("every live key").value()).unwrap();
            let is_sent = sent
                .get(k)?
                .and_then(|v| parse::<SentRow>(v.value()))
                .is_some_and(|s| s.meta.same_version(&meta) && s.manifest == segments);
            let waits = queueable(&meta, &segments) && !is_sent;
            let size = if waits { meta.size } else { 0 };
            let off_host = is_sent || segments.iter().any(|s| s.remote.is_some());
            want.keys.push((k.to_vec(), waits, size, !off_host));
            want.waiting_bytes += size;
            if state.unreadable_unix.is_some() {
                assert!(waits, "only what waits is marked unreadable");
                want.unreadable += 1;
            }
            if waits {
                // Where it should wait is history the rows don't keep; that it waits, by
                // `queued_at`, from no later than its live change, they do.
                let at = state.queued_at.filter(|&at| at <= state.change);
                want.queue.push(queue_key(at.unwrap_or(0), k));
            }
        }
        let m = r.open_table(META)?;
        let counter = |n: &str| -> Result<u64> { Ok(m.get(n)?.map_or(0, |v| v.value())) };
        let mut have = BackupDerived {
            named_bytes: counter(NAMED_BYTES)?,
            named_files: counter(NAMED_FILES)?,
            waiting_bytes: counter(WAITING_BYTES)?,
            unreadable: counter(UNREADABLE_FILES)?,
            queue: Vec::new(),
            keys: Vec::new(),
        };
        for item in r.open_table(BACKUP_QUEUE)?.iter()? {
            have.queue.push(item?.0.value().to_vec());
        }
        for item in ks.iter()? {
            let (k, v) = item?;
            let state: KeyState = parse(v.value()).expect("key_state parses");
            have.keys.push((
                k.value().to_vec(),
                state.queued_at.is_some(),
                state.queued_bytes,
                state.waiting_unix.is_some(),
            ));
        }
        for d in [&mut want, &mut have] {
            d.queue.sort();
            d.keys.sort();
        }
        Ok((want, have))
    }

    /// Make this index look like one from before layout 4: no backup state at all.
    pub fn forget_backup_state(&self) -> Result<()> {
        self.write(|w| {
            macro_rules! clear {
                ($($t:ident),*) => {$( w.open_table($t)?.retain(|_, _| false)?; )*};
            }
            clear!(
                KEY_STATE,
                BACKUP_QUEUE,
                BACKUP_SENT,
                SEGMENT_SENT,
                SEND_PENDING,
                BACKUP_UNNAMED,
                PART_LISTS
            );
            let mut m = w.open_table(META)?;
            for k in [
                CHANGE_SEQ,
                NAMED_BYTES,
                NAMED_FILES,
                COPY_SEQ,
                WAITING_BYTES,
                UNREADABLE_FILES,
                super::backup_copy::COPIED_SEQ,
            ] {
                m.remove(k)?;
            }
            Ok(())
        })
    }
}
