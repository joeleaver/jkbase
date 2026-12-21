//! Remote objects waiting to be deleted at a slow-tier provider copy
//! (docs/cold-storage-tier-design.md, "Deletion"). A project's `garbage` list lives in its own
//! index, which project deletion removes; so before the directory goes, every remote segment
//! (live, pending and garbage) is handed over here, where it outlives the project until every
//! copy confirms the delete. Without it we would pay for unreadable bytes forever.
//!
//! One entry per (target copy, object). A drainer works one target at a time:
//! [`Store::claim_remote_deletes`] leases a batch of due entries, then each is either
//! [`Store::remote_delete_done`] (removed) or [`Store::remote_delete_failed`] (retried later with
//! backoff). An entry is never dropped for failing: a lost entry is a leaked object. A claim whose
//! drainer died simply falls due again when its lease runs out.
//!
//! The strings are opaque to the store: `target` names a configured copy, `object` is the
//! provider object key (or the segment id the target maps to one). Both are host-minted, never
//! tenant input, but still checked: no NUL (the key separator) and bounded length.

use super::*;

/// Longest target name.
pub const MAX_REMOTE_TARGET: usize = 64;
/// Longest object name (the S3 key limit).
pub const MAX_REMOTE_OBJECT: usize = 1024;
/// Longest retry delay: a provider outage doesn't push retries out further than this.
pub const REMOTE_DELETE_MAX_BACKOFF_SECS: u64 = 86_400;
/// First retry delay; doubles per failed attempt up to the maximum.
pub const REMOTE_DELETE_BASE_BACKOFF_SECS: u64 = 60;

/// One remote object to delete at one target copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDelete {
    /// The copy (provider + bucket) the object lives in.
    pub target: String,
    /// The provider object key, or the segment id the target maps to one.
    pub object: String,
    pub bytes: u64,
    pub project_id: String,
    pub tenant_id: Option<String>,
    pub enqueued_at: u64,
    /// Failed delete attempts so far.
    #[serde(default)]
    pub attempts: u32,
    /// The last failure, for the operator.
    #[serde(default)]
    pub last_error: Option<String>,
    /// When the entry may next be claimed: enqueue time, a lease's end, or a retry's.
    pub due: u64,
}

/// What a caller hands over; the store stamps the rest.
#[derive(Debug, Clone)]
pub struct RemoteDeleteRequest<'a> {
    pub target: &'a str,
    pub object: &'a str,
    pub bytes: u64,
    pub project_id: &'a str,
    pub tenant_id: Option<&'a str>,
}

fn check_target(target: &str) -> Result<()> {
    anyhow::ensure!(
        !target.is_empty() && target.len() <= MAX_REMOTE_TARGET && !target.contains('\0'),
        "invalid remote-delete target {target:?}"
    );
    Ok(())
}

fn check(target: &str, object: &str) -> Result<()> {
    check_target(target)?;
    anyhow::ensure!(
        !object.is_empty() && object.len() <= MAX_REMOTE_OBJECT && !object.contains('\0'),
        "invalid remote-delete object {object:?}"
    );
    Ok(())
}

fn entry_key(target: &str, object: &str) -> String {
    format!("{target}\0{object}")
}

fn due_key(target: &str, due: u64, object: &str) -> String {
    format!("{target}\0{due:020}\0{object}")
}

/// The retry delay after `attempts` failures.
pub fn remote_delete_backoff(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(20);
    REMOTE_DELETE_BASE_BACKOFF_SECS
        .saturating_mul(1u64 << shift)
        .min(REMOTE_DELETE_MAX_BACKOFF_SECS)
}

impl Store {
    /// Hand over a batch in ONE transaction: all of it is queued or none. Idempotent: an object
    /// already queued for a target keeps its entry (and its retry state). Returns how many were
    /// new.
    pub fn enqueue_remote_deletes(
        &self,
        batch: &[RemoteDeleteRequest<'_>],
        now: u64,
    ) -> Result<usize> {
        for r in batch {
            check(r.target, r.object)?;
        }
        let txn = self.db.begin_write()?;
        let mut added = 0;
        {
            let mut queue = txn.open_table(REMOTE_DELETE_QUEUE)?;
            let mut due = txn.open_table(REMOTE_DELETE_DUE)?;
            for r in batch {
                let key = entry_key(r.target, r.object);
                if queue.get(key.as_str())?.is_some() {
                    continue;
                }
                let entry = RemoteDelete {
                    target: r.target.to_string(),
                    object: r.object.to_string(),
                    bytes: r.bytes,
                    project_id: r.project_id.to_string(),
                    tenant_id: r.tenant_id.map(str::to_string),
                    enqueued_at: now,
                    attempts: 0,
                    last_error: None,
                    due: now,
                };
                queue.insert(key.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
                due.insert(due_key(r.target, now, r.object).as_str(), [].as_slice())?;
                added += 1;
            }
        }
        txn.commit()?;
        Ok(added)
    }

    /// Lease up to `max` entries of `target` that are due at `now`, oldest due first: each is
    /// pushed out to `now + lease_secs`, so a concurrent claim skips it and a drainer that dies
    /// holding it loses it only until then.
    pub fn claim_remote_deletes(
        &self,
        target: &str,
        now: u64,
        max: usize,
        lease_secs: u64,
    ) -> Result<Vec<RemoteDelete>> {
        check_target(target)?;
        let lo = format!("{target}\0");
        let hi = format!("{target}\0{:020}\u{1}", now);
        let txn = self.db.begin_write()?;
        let mut claimed = Vec::new();
        {
            let mut queue = txn.open_table(REMOTE_DELETE_QUEUE)?;
            let mut due = txn.open_table(REMOTE_DELETE_DUE)?;
            let picked: Vec<String> = due
                .range(lo.as_str()..hi.as_str())?
                .take(max)
                .map(|e| e.map(|(k, _)| k.value().to_string()))
                .collect::<std::result::Result<_, _>>()?;
            for dk in picked {
                let object = dk.splitn(3, '\0').nth(2).unwrap_or_default().to_string();
                let key = entry_key(target, &object);
                let Some(raw) = queue.get(key.as_str())?.map(|v| v.value().to_vec()) else {
                    // Can't happen (both written together); drop the orphan index row.
                    due.remove(dk.as_str())?;
                    continue;
                };
                let mut entry: RemoteDelete = serde_json::from_slice(&raw)?;
                due.remove(dk.as_str())?;
                entry.due = now.saturating_add(lease_secs);
                due.insert(due_key(target, entry.due, &object).as_str(), [].as_slice())?;
                queue.insert(key.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
                claimed.push(entry);
            }
        }
        txn.commit()?;
        Ok(claimed)
    }

    /// The target confirmed the delete (or the object was already gone): drop the entry.
    /// Returns false if there was none.
    pub fn remote_delete_done(&self, target: &str, object: &str) -> Result<bool> {
        check(target, object)?;
        let txn = self.db.begin_write()?;
        let existed = {
            let mut queue = txn.open_table(REMOTE_DELETE_QUEUE)?;
            let mut due = txn.open_table(REMOTE_DELETE_DUE)?;
            match queue.remove(entry_key(target, object).as_str())? {
                Some(raw) => {
                    let entry: RemoteDelete = serde_json::from_slice(raw.value())?;
                    drop(raw);
                    due.remove(due_key(target, entry.due, object).as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(existed)
    }

    /// The delete failed: count the attempt, keep `error`, and make the entry due again after
    /// [`remote_delete_backoff`]. Returns the updated entry, or `None` if there was none.
    pub fn remote_delete_failed(
        &self,
        target: &str,
        object: &str,
        now: u64,
        error: &str,
    ) -> Result<Option<RemoteDelete>> {
        check(target, object)?;
        let key = entry_key(target, object);
        let txn = self.db.begin_write()?;
        let updated = {
            let mut queue = txn.open_table(REMOTE_DELETE_QUEUE)?;
            let mut due = txn.open_table(REMOTE_DELETE_DUE)?;
            let raw = queue.get(key.as_str())?.map(|v| v.value().to_vec());
            match raw {
                Some(raw) => {
                    let mut entry: RemoteDelete = serde_json::from_slice(&raw)?;
                    due.remove(due_key(target, entry.due, object).as_str())?;
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.last_error = Some(error.chars().take(512).collect());
                    entry.due = now.saturating_add(remote_delete_backoff(entry.attempts));
                    due.insert(due_key(target, entry.due, object).as_str(), [].as_slice())?;
                    queue.insert(key.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
                    Some(entry)
                }
                None => None,
            }
        };
        txn.commit()?;
        Ok(updated)
    }

    /// Entries and bytes still queued for `target`: compared daily with the provider's own usage
    /// figures, and the alert for a drainer that has stopped.
    pub fn remote_delete_pending(&self, target: &str) -> Result<(u64, u64)> {
        check_target(target)?;
        let (lo, hi) = (format!("{target}\0"), format!("{target}\u{1}"));
        let txn = self.db.begin_read()?;
        let queue = txn.open_table(REMOTE_DELETE_QUEUE)?;
        let (mut count, mut bytes) = (0u64, 0u64);
        for e in queue.range(lo.as_str()..hi.as_str())? {
            let (_, v) = e?;
            let entry: RemoteDelete = serde_json::from_slice(v.value())?;
            count += 1;
            bytes = bytes.saturating_add(entry.bytes);
        }
        Ok((count, bytes))
    }
}
