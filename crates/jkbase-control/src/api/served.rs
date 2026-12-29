//! Recording which deployment a project serves (static-edge design, Part A "Which version").
//!
//! INVARIANT: an entry, in the store or the proxy's table, if present names the version `live`
//! points to. So an activation (deploy or rollback) WITHDRAWS the entry before it swaps `live`
//! ([`withdraw_served`]), and records the new one only at its COMMIT POINT: the moment it can no
//! longer be refused and undone, as the server tears down the old VM. In between (the swap, the
//! `current_version` write, a wait of up to ~80 s in the callback) there is no entry: the VM
//! answers, which is always correct, and a restart there finds nothing to rebuild. A refusal
//! that puts `live` back puts the withdrawn entry back after it ([`reinstate_served`]); any path
//! that leaves `live` on the new version without committing (a failed write after the swap, a
//! `live` that can't be restored) leaves no entry. Past the commit point, if the new VM then
//! fails to boot, the entry stays on the new version, as `live` does.

use super::*;

/// The deploy callback's handle on the commit point. The server calls [`commit`](Self::commit)
/// once past its last refusal, before it touches the old VM; from then on it never returns
/// [`DeployRefused`] or [`HostFull`]. A callback that returns without committing has committed if
/// it returns `Ok` or any error but those (the server's contract: a refusal is only ever returned
/// before teardown), so a callback that ignores the handle stays correct, only later.
pub struct DeployCommit(Option<tokio::sync::oneshot::Sender<()>>);

impl DeployCommit {
    /// The activation is committed: record the deployment the project now serves.
    pub fn commit(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }

    /// A handle and the receiver that resolves `Ok` once it commits (`Err` if it is dropped
    /// uncommitted).
    pub fn channel() -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Self(Some(tx)), rx)
    }

    /// A handle nobody listens to, for a callback run that activates nothing (restart reboots
    /// the version already served).
    pub fn unobserved() -> Self {
        Self(None)
    }
}

/// How a run of the deploy callback ended.
pub(super) struct CallbackOutcome {
    pub(super) result: anyhow::Result<()>,
    /// The commit point was passed: the served deployment was recorded, and the activation must
    /// not be undone whatever `result` says.
    pub(super) committed: bool,
}

/// Run the deploy callback for `project` at `version` (its tree already swapped live), recording
/// the served deployment at the commit point the callback signals, or, failing a signal, when it
/// returns anything but a refusal. With no callback (no orchestrator) nothing can refuse after
/// the swap, so the activation commits at once.
pub(super) async fn run_deploy_callback(
    state: &AppState,
    project: &Project,
    version: u64,
) -> CallbackOutcome {
    let Some(cb) = &state.deploy_callback else {
        commit_served(state, project, version).await;
        return CallbackOutcome {
            result: Ok(()),
            committed: true,
        };
    };
    let (commit, mut rx) = DeployCommit::channel();
    let mut run = cb(project.id.clone(), version, commit);
    let mut committed = false;
    let mut listening = true;
    let result = loop {
        tokio::select! {
            r = &mut run => break r,
            signal = &mut rx, if listening => {
                listening = false; // sent, or the handle was dropped uncommitted
                if signal.is_ok() {
                    commit_served(state, project, version).await;
                    committed = true;
                }
            }
        }
    };
    let refused = result.as_ref().is_err_and(is_refusal);
    if committed && refused {
        tracing::error!(project_id = %project.id, version,
            "deploy callback refused AFTER its commit point; the activation stands");
    } else if !committed && !refused {
        commit_served(state, project, version).await;
        committed = true;
    }
    CallbackOutcome { result, committed }
}

/// The commit point: put the version's staged access map in force, then persist `project`'s new
/// served deployment and apply it to the table, off the async executor
/// (a synchronous redb write). If the write fails, the project's entry is dropped from the table
/// and (best effort) the store, so neither keeps pointing at the version just torn down: no entry
/// is always safe (the VM answers), a stale one is not.
async fn commit_served(state: &AppState, project: &Project, version: u64) {
    let (store, table, project) = (
        state.store.clone(),
        state.served_deployments.clone(),
        project.clone(),
    );
    let id = project.id.clone();
    let recorded = tokio::task::spawn_blocking(move || {
        // Failed, the staged map stays in force only where the previous one agrees: too narrow
        // until the next deploy, never too wide. The activation can't be undone from here.
        if let Err(e) = store.commit_access(&project, version) {
            tracing::error!(project_id = %project.id, version, error = format!("{e:#}"),
                "committing the access map failed; files this version opens stay private \
                 until the next deploy");
        }
        let recorded = table.sync(&project.id, || {
            store.record_served_deployment(&project, version).map(Some)
        });
        if recorded.is_err() {
            let _ = table.sync(&project.id, || {
                store.remove_served_deployment(&project.id).map(|_| None)
            });
        }
        recorded
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("served-deployment write panicked: {e}")));
    match recorded {
        Ok(()) => info!(project_id = %id, version, "served deployment committed"),
        Err(e) => tracing::error!(project_id = %id, version, error = %e,
            "recording the served deployment failed; the project takes the VM path"),
    }
}

/// Remove `project_id`'s entry from the store and the table BEFORE an activation swaps `live`,
/// returning it so a refusal can put it back. An `Err` means the stored row may still be there
/// (the table's copy is gone either way): the caller must not swap, or a restart before the
/// commit point would rebuild an entry for the version `live` just left.
pub(super) fn withdraw_served(
    state: &AppState,
    project_id: &str,
) -> anyhow::Result<Option<ServedDeployment>> {
    let mut withdrawn = None;
    state.served_deployments.sync(project_id, || {
        withdrawn = state.store.remove_served_deployment(project_id)?;
        anyhow::Ok(None)
    })?;
    Ok(withdrawn)
}

/// Put back the entry [`withdraw_served`] took, once a refused activation has restored `live`
/// and `current_version` to the version it names. The store refuses it unless the project's row
/// is on that version again ([`NotServing`](crate::store::NotServing)); a refusal or failure
/// leaves no entry, which is safe.
pub(super) fn reinstate_served(state: &AppState, project: &Project, entry: ServedDeployment) {
    if let Err(e) = state.served_deployments.sync(&project.id, || {
        state
            .store
            .put_served_deployment(project, &entry)
            .map(|()| Some(entry.clone()))
    }) {
        tracing::warn!(project_id = %project.id, version = entry.version, error = %e,
            "served deployment not reinstated; the project takes the VM path");
    }
}

/// Re-read `project_id`'s served deployment from the store into the table (after a delete or a
/// needs-redeploy write dropped the stored row). A read error drops the entry.
pub(super) fn resync_served(state: &AppState, project_id: &str) {
    if let Err(e) = state
        .served_deployments
        .sync(project_id, || state.store.get_served_deployment(project_id))
    {
        tracing::warn!(project_id, error = %e,
            "served deployment unreadable; dropped from the table");
    }
}

/// Rebuild `table` from the store (server boot), first deleting every stored entry that no
/// longer matches its project ([`Store::prune_stale_served_deployments`]): a restart between an
/// activation's swap and its commit point, or after a failure that left the store behind, must
/// not resurrect an entry for a version `live` has left. A store error leaves the table empty
/// (every project takes the VM path) and is returned.
pub fn rebuild_served_deployments(
    store: &Store,
    table: &ServedDeployments,
) -> anyhow::Result<usize> {
    table.rebuild(|| store.prune_stale_served_deployments())
}
