//! Early deletions into the per-owner ledger. A slow object deleted or overwritten before its
//! 30-day minimum keeps counting toward its owner's budget and bill until then
//! (`jkbase_control::store::slow_ledger`).
//!
//! **The record is the engine's REMOTE_GARBAGE row, not the notice.** A remote segment retired
//! from a manifest sits in the index's remote garbage, with its size and write time, until every
//! copy confirms its delete. The engine's retired hook ([`retired_hook`]) only makes the ledger
//! prompt; the sweep's [`catch_up`] re-reads those rows, and the ledger is idempotent per segment
//! id, so a crash between the commit and the notice neither loses nor doubles a row. Whoever
//! confirms a remote delete (`slow_remote::drainer`) must [`record_retired`] the claimed rows
//! first: the confirmation removes the last durable copy of the facts.

use jkbase_control::store::{EarlyDelete, LedgerOwner, Store};
use jkbase_objectstore::{ObjectStore, RemoteGarbage, RemoteRetiredHook, RemoteState};
use std::sync::Arc;
use tracing::warn;

use crate::objectstore_service::request::now_secs;

/// One retired remote segment, as the ledger takes it. Build from garbage with [`charged`].
pub(crate) struct Retired<'a> {
    pub id: &'a str,
    pub size: u64,
    pub written: u64,
}

impl<'a> From<&'a RemoteGarbage> for Retired<'a> {
    fn from(g: &'a RemoteGarbage) -> Self {
        Self {
            id: &g.id,
            size: g.size,
            written: g.written,
        }
    }
}

/// The garbage that is charged: everything but copies of a move that never swapped in
/// ([`RemoteGarbage::never_live`]). Those were never the tenant's object on the slow tier.
pub(crate) fn charged(g: &[RemoteGarbage]) -> impl Iterator<Item = Retired<'_>> {
    g.iter().filter(|g| !g.never_live).map(Retired::from)
}

/// Record `retired` segments of `project_id` (owned by `tenant`) as early deletions. Those past
/// their minimum, or already counted, are skipped by the ledger. Returns how many counted.
pub(crate) fn record_retired(
    control: &Store,
    project_id: &str,
    tenant: Option<&str>,
    retired: &[Retired<'_>],
) -> anyhow::Result<usize> {
    if retired.is_empty() {
        return Ok(0);
    }
    let owner = LedgerOwner::of(tenant, project_id);
    let entries: Vec<EarlyDelete<'_>> = retired
        .iter()
        .map(|r| EarlyDelete {
            owner,
            project_id,
            segment_id: r.id,
            bytes: r.size,
            written_at: r.written,
        })
        .collect();
    control.record_early_deletes(&entries, now_secs())
}

/// The engine's notice of remote segments a commit retired, for `project_id`: records them off
/// the async workers (a control-store write). Best effort by design — see the module doc.
pub(crate) fn retired_hook(control: Store, project_id: String) -> RemoteRetiredHook {
    Arc::new(move |retired: &[RemoteGarbage]| {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return; // no runtime: the sweep's catch-up records them
        };
        let (control, project_id, retired) =
            (control.clone(), project_id.clone(), retired.to_vec());
        rt.spawn_blocking(move || {
            // Owner at retirement. A project gone meanwhile is the delete handover's to charge.
            let tenant = match control.get_project(&project_id) {
                Ok(Some(p)) => p.tenant_id,
                _ => return,
            };
            let rows: Vec<Retired<'_>> = charged(&retired).collect();
            if let Err(e) = record_retired(&control, &project_id, tenant.as_deref(), &rows) {
                warn!(project = %project_id, error = %e, "slow ledger: notice not recorded; the sweep will");
            }
        });
    })
}

/// Record every remote-garbage row of `store` (the durable source). Idempotent; driven by the
/// object-store sweep. Returns how many counted (new ones only).
pub(crate) async fn catch_up(
    control: &Store,
    store: &ObjectStore,
    project_id: &str,
    tenant: Option<&str>,
) -> anyhow::Result<usize> {
    let owned: Vec<(String, u64, u64)> = store
        .all_remote_ids()
        .await?
        .into_iter()
        .filter(|r| r.state == RemoteState::Garbage && !r.never_live)
        .map(|r| (r.id, r.size, r.written))
        .collect();
    let control = control.clone();
    let (pid, tenant) = (project_id.to_string(), tenant.map(str::to_string));
    tokio::task::spawn_blocking(move || {
        let rows: Vec<Retired<'_>> = owned
            .iter()
            .map(|(id, size, written)| Retired {
                id,
                size: *size,
                written: *written,
            })
            .collect();
        record_retired(&control, &pid, tenant.as_deref(), &rows)
    })
    .await?
}
