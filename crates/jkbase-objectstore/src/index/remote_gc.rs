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

/// The copies a `remote_pending` (`garbage` false) or `remote_garbage` row names; `None`
/// for a row this code never wrote.
pub(super) fn row_copies(raw: &[u8], garbage: bool) -> Option<Vec<RemoteCopy>> {
    if garbage {
        serde_json::from_slice::<RemoteGarbageRow>(raw)
            .ok()
            .map(|r| r.copies)
    } else {
        serde_json::from_slice::<RemotePendingRow>(raw)
            .ok()
            .map(|r| r.copies)
    }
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
    /// Copies of a move that never swapped in (see [`RemoteGarbage::never_live`]).
    #[serde(default)]
    never_live: bool,
}

impl RemoteGarbageRow {
    fn into_garbage(self, id: String) -> RemoteGarbage {
        let done = self.done;
        RemoteGarbage {
            id,
            size: self.size,
            written: self.written,
            retired: self.retired,
            never_live: self.never_live,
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
    /// fails its swap instead of referencing copies being deleted. Rows `held` names (a
    /// GET still streaming them) are passed over and don't count toward `limit`, so held
    /// rows at the front can't starve the ones behind them.
    pub fn claim_remote_due(
        &self,
        now: u64,
        limit: usize,
        held: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<RemoteGarbage>> {
        self.write(|w| {
            let mut stale = Vec::new();
            for item in w.open_table(REMOTE_PENDING)?.iter()? {
                let (id, v) = item?;
                match serde_json::from_slice::<RemotePendingRow>(v.value()) {
                    Ok(r) if r.since.saturating_add(PENDING_ORPHAN_AGE) <= now => {
                        stale.push(id.value().to_string())
                    }
                    Ok(_) => {}
                    // Can't name its copies, so it can't become garbage; left (and reported)
                    // rather than failing the claim and stalling every other row behind it.
                    Err(e) => {
                        tracing::warn!(id = id.value(), error = %e, "unreadable remote pending row")
                    }
                }
            }
            for id in &stale {
                discard_remote_pending_in(w, id, now)?;
            }
            let mut out = Vec::new();
            for item in w.open_table(REMOTE_GARBAGE)?.iter()? {
                if out.len() == limit {
                    break;
                }
                let (id, v) = item?;
                if held(id.value()) {
                    continue;
                }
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
    /// segments awaiting a backup are local, so neither appears. A row that doesn't parse
    /// fails the whole listing: its remote bytes can't be named, and a partial list would
    /// let the caller delete the directory that is their only record.
    pub fn all_remote_ids(&self) -> Result<Vec<RemoteRecord>> {
        let mut out = Vec::new();
        self.for_each_remote(&mut |r| out.push(r))?;
        Ok(out)
    }

    /// The remote segments of [`all_remote_ids`](Self::all_remote_ids) with a copy whose
    /// object id starts with `prefix`, each keeping only those copies: one slice of the id
    /// space, so a caller walking every slice in turn (the provider check) holds a fraction of
    /// a large index at a time. Fails on an unreadable row, as `all_remote_ids` does.
    pub fn remote_ids_with_prefix(&self, prefix: &str) -> Result<Vec<RemoteRecord>> {
        let mut out = Vec::new();
        self.for_each_remote(&mut |mut r| {
            r.copies.retain(|c| c.object_id.starts_with(prefix));
            if !r.copies.is_empty() {
                out.push(r);
            }
        })?;
        Ok(out)
    }

    fn for_each_remote(&self, f: &mut dyn FnMut(RemoteRecord)) -> Result<()> {
        let r = self.db.begin_read()?;
        let corrupt = |what: &str| ObjectError::CorruptMeta(what.to_string());
        for item in r.open_table(MANIFESTS)?.iter()? {
            let (k, v) = item?;
            let segments = segments_of(v.value())
                .ok_or_else(|| corrupt(&String::from_utf8_lossy(k.value())))?;
            for s in segments {
                if let Some(p) = s.remote {
                    f(RemoteRecord {
                        id: s.id,
                        size: s.size,
                        written: p.written,
                        state: RemoteState::Live,
                        never_live: false,
                        copies: p.copies,
                    });
                }
            }
        }
        for item in r.open_table(REMOTE_PENDING)?.iter()? {
            let (id, v) = item?;
            let row = serde_json::from_slice::<RemotePendingRow>(v.value())
                .map_err(|_| corrupt(id.value()))?;
            f(RemoteRecord {
                id: id.value().to_string(),
                size: row.size,
                written: row.since,
                state: RemoteState::Pending,
                never_live: true,
                copies: row.copies,
            });
        }
        for item in r.open_table(REMOTE_GARBAGE)?.iter()? {
            let (id, v) = item?;
            let row = serde_json::from_slice::<RemoteGarbageRow>(v.value())
                .map_err(|_| corrupt(id.value()))?;
            let g = row.into_garbage(id.value().to_string());
            f(RemoteRecord {
                id: g.id,
                size: g.size,
                written: g.written,
                state: RemoteState::Garbage,
                never_live: g.never_live,
                copies: g.copies,
            });
        }
        Ok(())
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

    /// Store `raw` as `id`'s row in `table` (`remote_pending`, `remote_garbage` or
    /// `manifests`, the last keyed `bkt\0<id>`), as corruption would leave it.
    #[cfg(test)]
    pub fn put_raw_remote_row(&self, table: &str, id: &str, raw: &[u8]) -> Result<()> {
        self.write(|w| {
            match table {
                "remote_pending" => {
                    w.open_table(REMOTE_PENDING)?.insert(id, raw)?;
                }
                "remote_garbage" => {
                    w.open_table(REMOTE_GARBAGE)?.insert(id, raw)?;
                }
                "manifests" => {
                    let k = obj_key("bkt", id);
                    w.open_table(MANIFESTS)?.insert(k.as_slice(), raw)?;
                }
                _ => unreachable!("no table {table}"),
            }
            Ok(())
        })
    }
}

/// Record `g` as remote garbage. A row already there is refused, never replaced: its
/// copies (and the deletes already confirmed) would be forgotten and their bytes leak.
/// Every path hands an id here at most once (ids are unique and leave the table they
/// came from in the same transaction), so a clash is a bug, failed loudly.
pub(super) fn add_remote_garbage(w: &WriteTransaction, g: &RemoteGarbage) -> Result<()> {
    let row = RemoteGarbageRow {
        size: g.size,
        written: g.written,
        retired: g.retired,
        copies: g.copies.clone(),
        done: Vec::new(),
        never_live: g.never_live,
    };
    let mut t = w.open_table(REMOTE_GARBAGE)?;
    if t.get(g.id.as_str())?.is_some() {
        return Err(ObjectError::Io(std::io::Error::other(format!(
            "remote segment {} is already garbage",
            g.id
        ))));
    }
    t.insert(g.id.as_str(), json(&row).as_slice())?;
    Ok(())
}

/// Move remote pending `id` to remote garbage; `None` if it wasn't pending. Its copies
/// count from when the write began (the provider bills from the first byte), and are marked
/// [`never_live`](RemoteGarbage::never_live): no object ever read from them, so no tenant is
/// charged their early delete.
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
        never_live: true,
        copies: row.copies,
    };
    add_remote_garbage(w, &g)?;
    Ok(Some(g))
}
