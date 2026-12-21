//! The index copy an off-host backup ships ([`Index::backup_snapshot`]). Unlike a raw
//! [`Index::snapshot_to`], which names every local segment whether or not it ever left the
//! host, it holds only what is already off-host, so a restore from it never names a file
//! that isn't there:
//!
//! - A slow-tier (all-remote) version is copied as is, with its exact remote version ids:
//!   the slow tier is its off-host copy. Never a part, never counted.
//! - A local version equal to the key's `backup_sent` row is named; each segment is a
//!   part, the file `segment_sent` records.
//! - Otherwise the key's sent version, if any, stands in for it, and the live one is
//!   listed as not backed up.
//!
//! Every table's fate is decided in [`TABLE_FATES`], every `meta` key's in [`meta_fate`]:
//! a table or key added without a decision fails a test or refuses the copy, never slips
//! in or out unseen. Awaiting-release rows must go: their local segments are not off-host
//! and won't exist on a restored root.
//!
//! Built from ONE read transaction (see `snapshot`): a write racing the copy is wholly in
//! the live index's later state, never half in the copy, and the view's numbers are those
//! of exactly the state copied.

use super::backup::*;
use super::mover::SWAP_SEQ;
use super::snapshot::{check_tables, copy_table, publish};
use super::*;
use crate::store::{BackupView, NotBackedUp, SentSegment, ViewPart};
use redb::{ReadTransaction, TableHandle};
use std::fs::File;
use std::io;

/// What a copy does with a table, or a `meta` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    /// Copied row for row.
    Kept,
    /// Present and empty.
    Emptied,
    /// Written from what the copy names.
    Rebuilt,
}

/// Every table of [`for_each_table!`] and what the copy does with it, with why.
pub(crate) const TABLE_FATES: [(&str, Fate); 21] = [
    // Configuration; no bytes.
    ("buckets", Fate::Kept),
    // Only the versions the copy names.
    ("objects", Fate::Rebuilt),
    ("manifests", Fate::Rebuilt),
    // Unfinished uploads: their local parts were never sent.
    ("uploads", Fate::Emptied),
    ("parts", Fate::Emptied),
    // Local segment lifecycle: none of those files is on a restored root.
    ("pending", Fate::Emptied),
    ("garbage", Fate::Emptied),
    // Per key, `meta_fate`.
    ("meta", Fate::Rebuilt),
    // Remote copies still to delete: a restored index must still delete them.
    ("remote_pending", Fate::Kept),
    ("remote_garbage", Fate::Kept),
    // Swaps awaiting release: their local segments won't exist after a restore.
    ("local_awaiting_backup", Fate::Emptied),
    ("moved", Fate::Emptied),
    ("moved_by_remote", Fate::Emptied),
    // Derived from the named objects (`tier::ensure_totals`).
    ("to_move", Fate::Rebuilt),
    ("remote_live", Fate::Rebuilt),
    // Each named key's incarnation, at the version named.
    ("key_state", Fate::Rebuilt),
    // Every version the copy holds is sent or remote: nothing waits.
    ("backup_queue", Fate::Emptied),
    // Every row names a version the copy holds (the counters check it).
    ("backup_sent", Fate::Kept),
    // Only the named segments' files; in-flight sends name nothing yet.
    ("segment_sent", Fate::Rebuilt),
    // The sender's journal and the ledger's outbox: the live index's to finish, not a
    // restore's. A file in either is in no copy, so the keeper frees it once its lock ends.
    ("send_pending", Fate::Emptied),
    ("backup_unnamed", Fate::Emptied),
];

/// Every `meta` key and what the copy does with it; `None` for one with no decision,
/// which refuses the copy.
pub(super) fn meta_fate(k: &str) -> Option<Fate> {
    match k {
        // The layout this binary wrote; the swap number releases are judged by; the
        // change number every key state and sent row is below.
        "layout" | SWAP_SEQ | CHANGE_SEQ => Some(Fate::Kept),
        NAMED_BYTES | NAMED_FILES => Some(Fate::Rebuilt),
        _ if tier::TOTALS_META.contains(&k) => Some(Fate::Rebuilt),
        _ => None,
    }
}

fn invalid(why: String) -> ObjectError {
    ObjectError::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("backup copy: {why}"),
    ))
}

impl Index {
    /// Write the index copy an off-host backup ships to `dst` (never replaced: see
    /// `snapshot::publish`) and return what it names (module docs).
    pub fn backup_snapshot(&self, dst: &Path) -> Result<BackupView> {
        let r = self.db.begin_read()?;
        backup_snapshot_from(r, dst)
    }

    /// The read transaction a copy will be built from, for a test to write after.
    #[cfg(test)]
    pub fn begin_view(&self) -> Result<ReadTransaction> {
        Ok(self.db.begin_read()?)
    }

    /// Set the named-bytes counter, as a bookkeeping bug would.
    #[cfg(test)]
    pub fn poke_named_bytes(&self, v: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(META)?.insert(NAMED_BYTES, v)?;
            Ok(())
        })
    }

    /// [`backup_snapshot`](Self::backup_snapshot) of the state `r` reads.
    #[cfg(test)]
    pub fn backup_snapshot_from(&self, r: ReadTransaction, dst: &Path) -> Result<BackupView> {
        backup_snapshot_from(r, dst)
    }
}

fn backup_snapshot_from(r: ReadTransaction, dst: &Path) -> Result<BackupView> {
    check_tables(&r)?;
    macro_rules! names {
        (; $($t:ident),*) => { [$($t.name()),*] };
    }
    for t in for_each_table!(names!()) {
        if !TABLE_FATES.iter().any(|(n, _)| *n == t) {
            return Err(invalid(format!("table {t} has no decision")));
        }
    }
    publish(dst, |file: File| {
        let copy = redb::Builder::new().create_file(file)?;
        let w = copy.begin_write()?;
        let view = fill(&r, &w)?;
        w.commit()?;
        Ok(view)
    })
}

/// What [`copy_objects`] names, as it goes.
#[derive(Default)]
struct Named {
    parts: BTreeMap<String, SentSegment>,
    not_backed_up: Vec<NotBackedUp>,
    bytes: u64,
    files: u64,
}

fn fill(r: &ReadTransaction, w: &WriteTransaction) -> Result<BackupView> {
    macro_rules! create {
        ($w:ident; $($t:ident),*) => {$( $w.open_table($t)?; )*};
    }
    // Every table present, so the copy opens with exactly the live table set.
    for_each_table!(create!(w));
    let meta = r.open_table(META)?;
    {
        let mut m = w.open_table(META)?;
        for item in meta.iter()? {
            let (k, v) = item?;
            match meta_fate(k.value()) {
                Some(Fate::Kept) => {
                    m.insert(k.value(), v.value())?;
                }
                Some(_) => {}
                None => return Err(invalid(format!("meta key {} has no decision", k.value()))),
            }
        }
    }
    let get = |n: &str| -> Result<u64> { Ok(meta.get(n)?.map_or(0, |v| v.value())) };
    let (seq, change) = (get(SWAP_SEQ)?, get(CHANGE_SEQ)?);
    let counters = (get(NAMED_BYTES)?, get(NAMED_FILES)?);
    copy_table(r, w, BUCKETS)?;
    copy_table(r, w, REMOTE_PENDING)?;
    copy_table(r, w, REMOTE_GARBAGE)?;
    let named = copy_objects(r, w)?;
    // The counters are what the ledger is told the copies hold; a copy naming anything
    // else would misstate the tenant's off-host bytes, so it is refused, never shipped.
    if (named.bytes, named.files) != counters {
        return Err(invalid(format!(
            "names {} bytes in {} versions, the counters say {} in {}",
            named.bytes, named.files, counters.0, counters.1
        )));
    }
    {
        let mut m = w.open_table(META)?;
        m.insert(NAMED_BYTES, named.bytes)?;
        m.insert(NAMED_FILES, named.files)?;
    }
    // No totals marker was copied: this recounts the totals, move queue and live remote
    // ids from the objects just written.
    tier::ensure_totals(w)?;
    Ok(BackupView {
        seq,
        change,
        parts: named
            .parts
            .into_iter()
            .map(|(segment, sent)| ViewPart { segment, sent })
            .collect(),
        not_backed_up: named.not_backed_up,
        named_bytes: named.bytes,
        named_files: named.files,
    })
}

/// Write each live key's off-host version (module docs) with its key state, sent row and
/// segment files. Rows the engine wrote that don't parse, or contradict the backup
/// invariants, refuse the copy: a guess here would be shipped as a backup.
fn copy_objects(r: &ReadTransaction, w: &WriteTransaction) -> Result<Named> {
    let (objects, manifests) = (r.open_table(OBJECTS)?, r.open_table(MANIFESTS)?);
    let (ks, sent_t, seg_t) = (
        r.open_table(KEY_STATE)?,
        r.open_table(BACKUP_SENT)?,
        r.open_table(SEGMENT_SENT)?,
    );
    let (mut objects_w, mut manifests_w) = (w.open_table(OBJECTS)?, w.open_table(MANIFESTS)?);
    let (mut ks_w, mut sent_w, mut seg_w) = (
        w.open_table(KEY_STATE)?,
        w.open_table(BACKUP_SENT)?,
        w.open_table(SEGMENT_SENT)?,
    );
    let mut named = Named::default();
    for item in objects.iter()? {
        let (k, meta_raw) = item?;
        let (k, meta_raw) = (k.value(), meta_raw.value());
        let Some((bucket, key)) = split_obj_key(k) else {
            return Err(invalid("an object key that is not bucket/key".into()));
        };
        let at = || format!("{bucket}/{key}");
        let corrupt = || ObjectError::CorruptMeta(at());
        let meta: ObjectMeta = serde_json::from_slice(meta_raw).map_err(|_| corrupt())?;
        let manifest_raw = manifests.get(k)?.ok_or_else(corrupt)?;
        let segments = segments_of(manifest_raw.value()).ok_or_else(corrupt)?;
        let state: KeyState = ks
            .get(k)?
            .and_then(|v| serde_json::from_slice(v.value()).ok())
            .ok_or_else(corrupt)?;
        let sent_raw = sent_t.get(k)?.map(|v| v.value().to_vec());
        let sent = match &sent_raw {
            Some(v) => Some(serde_json::from_slice::<SentRow>(v).map_err(|_| corrupt())?),
            None => None,
        };
        // Never empty: an empty object is one empty segment.
        let remote = !segments.is_empty() && segments.iter().all(|s| s.remote.is_some());
        if remote {
            // A swap to remote unnames the key's sent version, so none can stand here.
            if sent.is_some() {
                return Err(invalid(format!("{} is remote and also named", at())));
            }
            objects_w.insert(k, meta_raw)?;
            manifests_w.insert(k, manifest_raw.value())?;
            let s = KeyState {
                queued_at: None,
                ..state
            };
            ks_w.insert(k, json(&s).as_slice())?;
            continue;
        }
        let (Some(sent), Some(sent_raw)) = (sent, sent_raw) else {
            named
                .not_backed_up
                .push(not_backed_up(bucket, key, &meta, false));
            continue;
        };
        if sent.meta != meta || sent.manifest != segments {
            named
                .not_backed_up
                .push(not_backed_up(bucket, key, &meta, true));
        }
        // `mark_sent` names only this incarnation's versions, and nothing newer than live.
        if !(state.born <= sent.change && sent.change <= state.change) {
            return Err(invalid(format!(
                "{}: sent version outside its key's life",
                at()
            )));
        }
        for s in &sent.manifest {
            let row = seg_t
                .get(s.id.as_str())?
                .and_then(|v| serde_json::from_slice::<SegmentSentRow>(v.value()).ok());
            let Some(row) = row.filter(|_| s.remote.is_none()) else {
                return Err(invalid(format!(
                    "{}: segment {} has no sent file",
                    at(),
                    s.id
                )));
            };
            if row.sent.data_size != s.size {
                return Err(invalid(format!(
                    "{}: segment {} sent at another size",
                    at(),
                    s.id
                )));
            }
            seg_w.insert(s.id.as_str(), json(&row).as_slice())?;
            named.bytes = named.bytes.saturating_add(row.sent.sealed_size);
            if named.parts.insert(s.id.clone(), row.sent).is_some() {
                return Err(invalid(format!("segment {} named twice", s.id)));
            }
        }
        named.files += 1;
        objects_w.insert(k, json(&sent.meta).as_slice())?;
        manifests_w.insert(k, json(&sent.manifest).as_slice())?;
        sent_w.insert(k, sent_raw.as_slice())?;
        let s = KeyState {
            born: state.born,
            change: sent.change,
            queued_at: None,
        };
        ks_w.insert(k, json(&s).as_slice())?;
    }
    Ok(named)
}

fn not_backed_up(bucket: &str, key: &str, meta: &ObjectMeta, older_named: bool) -> NotBackedUp {
    NotBackedUp {
        bucket: bucket.to_string(),
        key: key.to_string(),
        size: meta.size,
        storage_class: meta.storage_class,
        older_named,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// A table added to [`for_each_table!`] needs a decision here before any copy is made;
    /// each table has exactly one.
    #[test]
    fn every_table_has_a_copy_decision() {
        macro_rules! names {
            (; $($t:ident),*) => { [$($t.name()),*] };
        }
        let defined: BTreeSet<&str> = for_each_table!(names!()).into_iter().collect();
        let decided: BTreeSet<&str> = TABLE_FATES.iter().map(|(n, _)| *n).collect();
        assert_eq!(defined, decided);
        assert_eq!(decided.len(), TABLE_FATES.len(), "a table decided twice");
    }

    /// Every `meta` key the engine writes has a decision; an unknown one refuses the copy
    /// and leaves no file.
    #[test]
    fn an_undecided_meta_key_refuses_the_copy() {
        for k in ["layout", SWAP_SEQ, CHANGE_SEQ, NAMED_BYTES, NAMED_FILES]
            .into_iter()
            .chain(tier::TOTALS_META)
        {
            assert!(meta_fate(k).is_some(), "{k}");
        }
        let dir = std::env::temp_dir().join(format!("jkb-ix-view-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ix = Index::open(&dir.join("ix.redb")).unwrap();
        ix.backup_snapshot(&dir.join("ok.redb")).unwrap();
        ix.write(|w| {
            w.open_table(META)?.insert("added.later", 1)?;
            Ok(())
        })
        .unwrap();
        let dst = dir.join("copy.redb");
        let err = ix.backup_snapshot(&dst).unwrap_err();
        assert!(err.to_string().contains("meta key added.later"), "{err}");
        assert!(!dst.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "temp removed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
