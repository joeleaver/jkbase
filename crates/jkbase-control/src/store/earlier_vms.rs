//! What the store keeps about VMs that an earlier release started, until the last of them is gone: since
//! when they are being replaced, whose the operator lets be for now, and how long one may run that was
//! restored late. When one is replaced is the server's decision; here are only the facts it needs, which
//! have to outlive a restart.
//!
//! A tenant reaches none of it: only the operator's routes write a deferral, and it has a table of its
//! own, so no project setting and no deploy can carry one.

use super::*;

/// The farthest ahead a deferral may end. It may be renewed.
pub const EARLIER_DEFERRAL_MAX_SECS: u64 = 30 * 86_400;

const SINCE: &str = "since";

/// The operator lets a project's VMs be until then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierDeferral {
    pub until_unix: u64,
    pub set_unix: u64,
    /// The incarnation it was set for ([`Project::generation`]): another one's is nobody's.
    generation: String,
}

/// What came of setting a deferral.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferralSet {
    Set,
    NoSuchProject,
    /// Not after now, or more than [`EARLIER_DEFERRAL_MAX_SECS`] ahead.
    BadEnd,
}

/// What a deleted project had.
pub(super) fn forget_in(txn: &redb::WriteTransaction, project: &str) -> Result<()> {
    txn.open_table(EARLIER_VM_DEFERRALS)?.remove(project)?;
    let mut terms = txn.open_table(EARLIER_VM_TERMS)?;
    terms.remove(project)?;
    terms.remove(format!("{project}.db").as_str())?;
    Ok(())
}

impl Store {
    /// Since when VMs of earlier releases are being replaced on this host, unix seconds: `now` if this is
    /// the first time anybody asks, and the same ever after.
    pub fn earlier_vms_since(&self, now: u64) -> Result<u64> {
        let txn = self.db.begin_write()?;
        let since = {
            let mut table = txn.open_table(EARLIER_VMS_SINCE)?;
            let known = table.get(SINCE)?.map(|v| v.value());
            if known.is_none() {
                table.insert(SINCE, now)?;
            }
            known.unwrap_or(now)
        };
        txn.commit()?;
        Ok(since)
    }

    /// Let the VMs of `project` be until `until`, instead of what was set before.
    pub fn set_earlier_deferral(&self, project: &str, until: u64, now: u64) -> Result<DeferralSet> {
        if until <= now || until - now > EARLIER_DEFERRAL_MAX_SECS {
            return Ok(DeferralSet::BadEnd);
        }
        // Mints one for a row without, which a write transaction of ours would wait for.
        let Some(generation) = self.project_generation(project)? else {
            return Ok(DeferralSet::NoSuchProject);
        };
        let txn = self.db.begin_write()?;
        {
            // A delete in between took its deferral with it, and must not get another.
            let projects = txn.open_table(PROJECTS)?;
            let now_is = match projects.get(project)? {
                Some(row) => serde_json::from_slice::<Project>(row.value())?.generation,
                None => None,
            };
            if now_is.as_ref() != Some(&generation) {
                return Ok(DeferralSet::NoSuchProject);
            }
            let row = EarlierDeferral {
                until_unix: until,
                set_unix: now,
                generation,
            };
            let row = serde_json::to_vec(&row)?;
            let mut table = txn.open_table(EARLIER_VM_DEFERRALS)?;
            table.insert(project, row.as_slice())?;
        }
        txn.commit()?;
        Ok(DeferralSet::Set)
    }

    /// The deferral of `project` as it is now, ended or not. An error is one that can't be read: whoever
    /// decides then has to take it for one that holds.
    pub fn earlier_deferral(&self, project: &str) -> Result<Option<EarlierDeferral>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(EARLIER_VM_DEFERRALS)?;
        let Some(row) = table.get(project)? else {
            return Ok(None);
        };
        let row: EarlierDeferral = serde_json::from_slice(row.value())
            .with_context(|| format!("the deferral of {project}"))?;
        let projects = txn.open_table(PROJECTS)?;
        let generation = match projects.get(project)? {
            Some(p) => serde_json::from_slice::<Project>(p.value())?.generation,
            None => None,
        };
        Ok(Some(row).filter(|row| Some(&row.generation) == generation.as_ref()))
    }

    /// The projects with a row, whatever it says.
    pub fn earlier_deferred_projects(&self) -> Result<Vec<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(EARLIER_VM_DEFERRALS)?;
        let ids = table.iter()?.map(|row| Ok(row?.0.value().to_string()));
        ids.collect()
    }

    /// Take the deferral of `project` away, also one that can't be read. Whether there was one.
    pub fn clear_earlier_deferral(&self, project: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let had = {
            let mut table = txn.open_table(EARLIER_VM_DEFERRALS)?;
            table.remove(project)?.is_some()
        };
        txn.commit()?;
        Ok(had)
    }

    /// The same of one that ended by `now`, but not of one that was renewed meanwhile.
    pub fn end_earlier_deferral(&self, project: &str, now: u64) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let ended = {
            let mut table = txn.open_table(EARLIER_VM_DEFERRALS)?;
            let ended = match table.get(project)? {
                Some(row) => serde_json::from_slice::<EarlierDeferral>(row.value())
                    .is_ok_and(|row| row.until_unix <= now),
                None => false,
            };
            if ended {
                table.remove(project)?;
            }
            ended
        };
        txn.commit()?;
        Ok(ended)
    }

    /// The VM `vm_id`, restored late, may run until `until`.
    pub fn set_earlier_vm_term(&self, vm_id: &str, until: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(EARLIER_VM_TERMS)?.insert(vm_id, until)?;
        txn.commit()?;
        Ok(())
    }

    pub fn earlier_vm_term(&self, vm_id: &str) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(EARLIER_VM_TERMS)?;
        Ok(table.get(vm_id)?.map(|v| v.value()))
    }

    /// Drop the terms of all VMs but those `still` names.
    pub fn keep_earlier_vm_terms(&self, still: impl Fn(&str) -> bool) -> Result<()> {
        let gone: Vec<String> = {
            let txn = self.db.begin_read()?;
            let table = txn.open_table(EARLIER_VM_TERMS)?;
            let ids = table.iter()?.map(|row| Ok(row?.0.value().to_string()));
            let ids: Vec<String> = ids.collect::<Result<_>>()?;
            ids.into_iter().filter(|id| !still(id)).collect()
        };
        if gone.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(EARLIER_VM_TERMS)?;
            for id in &gone {
                table.remove(id.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }
}
