//! The slow-tier copies a restored index names. The backup never held those bytes: the slow
//! tier is their only off-host home, so the restore can only look, and say what is gone.

use crate::slow_remote::config::{SlowTargets, check_name};
use crate::slow_remote::remote_key;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use jkbase_control::store::Store;
use jkbase_objectstore::{NamedObject, ObjectStore, RemoteCopy, RemoteState};
use std::collections::HashSet;

const CHECKS: usize = 16;

#[derive(Debug, Default)]
pub(crate) struct SlowReport {
    /// Objects with a copy that isn't at its target as the index says.
    pub(crate) missing: Vec<NamedObject>,
    /// Objects with a copy nobody could ask about: no such target configured, or it didn't say.
    pub(crate) unchecked: Vec<NamedObject>,
    /// Why, for the first of those.
    pub(crate) unchecked_why: Option<String>,
}

enum Found {
    There,
    Gone,
    Unknown(String),
}

async fn look(targets: Option<&SlowTargets>, c: &RemoteCopy) -> Found {
    let Some(targets) = targets else {
        return Found::Unknown("no --slow-tier-config given".into());
    };
    let Some(t) = targets.get(&c.target) else {
        return Found::Unknown(format!("target {:?} is not configured", c.target));
    };
    let key = remote_key(&c.object_id).unwrap_or_default();
    match t.client.head(&key, Some(&c.version_id)).await {
        Ok(Some(h)) if h.size == c.sealed_len => Found::There,
        Ok(_) => Found::Gone,
        Err(e) => Found::Unknown(format!("target {:?}: {e}", c.target)),
    }
}

/// Look up every live slow-tier copy `store` names, by exact version and size. Never fails for
/// what a target holds or won't say, only for rows no mover writes.
pub(super) async fn check(
    store: &ObjectStore,
    targets: Option<&SlowTargets>,
) -> Result<SlowReport> {
    let mut copies = Vec::new();
    for r in store.all_remote_ids().await? {
        for c in r.copies {
            // Pending and garbage rows too: the server deletes by these names.
            check_name(&c.target).context("the index names a slow-tier target")?;
            if remote_key(&c.object_id).is_none() {
                bail!("the index names slow-tier object {:?}", c.object_id);
            }
            if r.state == RemoteState::Live {
                copies.push((r.id.clone(), c));
            }
        }
    }
    let mut report = SlowReport::default();
    let (mut gone, mut unknown) = (HashSet::new(), HashSet::new());
    let mut found = futures_util::stream::iter(copies)
        .map(|(id, c)| async move { (id, look(targets, &c).await) })
        .buffer_unordered(CHECKS);
    while let Some((id, f)) = found.next().await {
        match f {
            Found::There => {}
            Found::Gone => drop(gone.insert(id)),
            Found::Unknown(why) => {
                report.unchecked_why.get_or_insert(why);
                unknown.insert(id);
            }
        }
    }
    report.missing = store.objects_naming(gone).await?;
    report.unchecked = store.objects_naming(unknown).await?;
    Ok(report)
}

/// Every live slow-tier copy `store` names: target and object id.
pub(in crate::offsite) async fn live_names(store: &ObjectStore) -> Result<Vec<(String, String)>> {
    let all = store.all_remote_ids().await?;
    let live = all.into_iter().filter(|r| r.state == RemoteState::Live);
    Ok(live
        .flat_map(|r| r.copies)
        .map(|c| (c.target, c.object_id))
        .collect())
}

/// Drop from the delete queue every slow-tier object of `names`, which the restored index names
/// again (or, for `restore-control`, the index here still names, the queue being the restored
/// part): the index it replaces may have let go of one since the copy, and the drainer would
/// delete its bytes. If the restore is then given up, the provider check queues again what no
/// index names; its ledger row was written when it was first queued.
pub(in crate::offsite) fn keep(control: &Store, names: &[(String, String)]) -> Result<()> {
    for (target, object) in names {
        control.remote_delete_done(target, object)?;
    }
    Ok(())
}
