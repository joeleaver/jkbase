//! Remote garbage: segments in the slow tier nothing references, kept until every copy is
//! confirmed deleted (a provider outage can't leak bytes), and the project-delete
//! handover that lists every remote segment the project holds. The engine never deletes a
//! remote byte itself; the server claims rows here, deletes at each target, and confirms.

use super::*;
use crate::store::{RemoteRecord, RemoteState};

/// Copies of a remote segment being written by the mover.
#[derive(Serialize, Deserialize)]
pub(super) struct RemotePendingRow {
    pub since: u64,
    pub size: u64,
    pub copies: Vec<RemoteCopy>,
}

#[derive(Serialize, Deserialize)]
struct RemoteGarbageRow {
    size: u64,
    written: u64,
    retired: u64,
    copies: Vec<RemoteCopy>,
    /// Targets that confirmed the delete. The row goes when every copy's target is here.
    #[serde(default)]
    done: Vec<String>,
}

impl RemoteGarbageRow {
    fn into_garbage(self, id: String) -> RemoteGarbage {
        let done = self.done;
        RemoteGarbage {
            id,
            size: self.size,
            written: self.written,
            retired: self.retired,
            copies: self
                .copies
                .into_iter()
                .filter(|c| !done.contains(&c.target))
                .collect(),
        }
    }
}

impl Index {
    /// Up to `limit` remote garbage rows with the copies still to delete, after first
    /// retiring remote pending rows old enough that their mover is certainly dead — in
    /// this transaction, before any copy is deleted, so a mover that turns out to be alive
    /// fails its swap instead of referencing copies being deleted.
    pub fn claim_remote_due(&self, now: u64, limit: usize) -> Result<Vec<RemoteGarbage>> {
        self.write(|w| {
            let mut stale = Vec::new();
            for item in w.open_table(REMOTE_PENDING)?.iter()? {
                let (id, v) = item?;
                let since =
                    serde_json::from_slice::<RemotePendingRow>(v.value()).map_or(0, |r| r.since);
                if since.saturating_add(PENDING_ORPHAN_AGE) <= now {
                    stale.push(id.value().to_string());
                }
            }
            for id in &stale {
                discard_remote_pending_in(w, id, now)?;
            }
            let mut out = Vec::new();
            for item in w.open_table(REMOTE_GARBAGE)?.iter()?.take(limit) {
                let (id, v) = item?;
                match serde_json::from_slice::<RemoteGarbageRow>(v.value()) {
                    Ok(row) => out.push(row.into_garbage(id.value().to_string())),
                    // Can't name its copies; never written by this code (rows are JSON we
                    // serialized), so it is reported rather than silently dropped.
                    Err(e) => {
                        tracing::warn!(id = id.value(), error = %e, "unreadable remote garbage row")
                    }
                }
            }
            Ok(out)
        })
    }

    /// `target` deleted its copy of `id`. The row goes only when every copy has been
    /// confirmed, so a target that is down keeps the row (and the id) until it answers.
    /// Returns whether the row is gone; an unknown id is already gone. A target the row
    /// doesn't list is refused: confirming the wrong name must never drop a row.
    pub fn confirm_remote_deleted(&self, id: &str, target: &str) -> Result<bool> {
        self.write(|w| {
            let mut t = w.open_table(REMOTE_GARBAGE)?;
            let Some(v) = t.get(id)?.map(|v| v.value().to_vec()) else {
                return Ok(true);
            };
            let mut row: RemoteGarbageRow =
                serde_json::from_slice(&v).map_err(|_| ObjectError::CorruptMeta(id.to_string()))?;
            if !row.copies.iter().any(|c| c.target == target) {
                return Err(ObjectError::InvalidArgument(format!(
                    "remote segment {id} has no copy at {target}"
                )));
            }
            if !row.done.iter().any(|d| d == target) {
                row.done.push(target.to_string());
            }
            if row.copies.iter().all(|c| row.done.contains(&c.target)) {
                t.remove(id)?;
                return Ok(true);
            }
            t.insert(id, json(&row).as_slice())?;
            Ok(false)
        })
    }

    /// Every remote segment this project holds — live, pending and garbage — with what
    /// is left to delete, for the project-delete path to queue somewhere that outlives
    /// the project's directory before removing it. Staged parts are never remote (a part
    /// lands local and is only moved once it belongs to a completed object), and local
    /// segments awaiting a backup are local, so neither appears.
    pub fn all_remote_ids(&self) -> Result<Vec<RemoteRecord>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(MANIFESTS)?.iter()? {
            let (_, v) = item?;
            for s in segments_of(v.value()).unwrap_or_default() {
                if let Some(p) = s.remote {
                    out.push(RemoteRecord {
                        id: s.id,
                        size: s.size,
                        written: p.written,
                        state: RemoteState::Live,
                        copies: p.copies,
                    });
                }
            }
        }
        for item in r.open_table(REMOTE_PENDING)?.iter()? {
            let (id, v) = item?;
            if let Ok(row) = serde_json::from_slice::<RemotePendingRow>(v.value()) {
                out.push(RemoteRecord {
                    id: id.value().to_string(),
                    size: row.size,
                    written: row.since,
                    state: RemoteState::Pending,
                    copies: row.copies,
                });
            }
        }
        for item in r.open_table(REMOTE_GARBAGE)?.iter()? {
            let (id, v) = item?;
            if let Ok(row) = serde_json::from_slice::<RemoteGarbageRow>(v.value()) {
                let g = row.into_garbage(id.value().to_string());
                out.push(RemoteRecord {
                    id: g.id,
                    size: g.size,
                    written: g.written,
                    state: RemoteState::Garbage,
                    copies: g.copies,
                });
            }
        }
        Ok(out)
    }

    /// Remote garbage rows, read without retiring stale pending ones.
    #[cfg(test)]
    pub fn remote_garbage_ids(&self) -> Result<Vec<String>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(REMOTE_GARBAGE)?.iter()? {
            out.push(item?.0.value().to_string());
        }
        Ok(out)
    }
}

pub(super) fn add_remote_garbage(w: &WriteTransaction, g: &RemoteGarbage) -> Result<()> {
    let row = RemoteGarbageRow {
        size: g.size,
        written: g.written,
        retired: g.retired,
        copies: g.copies.clone(),
        done: Vec::new(),
    };
    w.open_table(REMOTE_GARBAGE)?
        .insert(g.id.as_str(), json(&row).as_slice())?;
    Ok(())
}

/// Move remote pending `id` to remote garbage; `None` if it wasn't pending. Its copies
/// count from when the write began: the provider bills from the first byte.
pub(super) fn discard_remote_pending_in(
    w: &WriteTransaction,
    id: &str,
    now: u64,
) -> Result<Option<RemoteGarbage>> {
    let Some(v) = w
        .open_table(REMOTE_PENDING)?
        .remove(id)?
        .map(|v| v.value().to_vec())
    else {
        return Ok(None);
    };
    let Ok(row) = serde_json::from_slice::<RemotePendingRow>(&v) else {
        return Err(ObjectError::CorruptMeta(id.to_string()));
    };
    let g = RemoteGarbage {
        id: id.to_string(),
        size: row.size,
        written: row.since,
        retired: now,
        copies: row.copies,
    };
    add_remote_garbage(w, &g)?;
    Ok(Some(g))
}
