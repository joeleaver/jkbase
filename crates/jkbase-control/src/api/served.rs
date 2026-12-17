//! Recording which deployment a project serves, at the activation's COMMIT POINT (static-edge
//! design, Part A "Which version"): the moment a deploy or rollback can no longer be refused and
//! undone, as the server tears down the old VM. Not at the `live` swap or `current_version`
//! write, which a refusal reverts, and not when the new VM is up: if it then fails to boot, the
//! entry stays on the new version, as `live` does.

use super::*;

/// The deploy callback's handle on the commit point. The server calls [`commit`](Self::commit)
/// once past its last refusal, before it touches the old VM; from then on it never returns
/// [`DeployRefused`]. A callback that returns without committing has committed if it returns
/// `Ok` or any error but [`DeployRefused`] (the server's contract: a refusal is only ever
/// returned before teardown), so a callback that ignores the handle stays correct, only later.
pub struct DeployCommit(Option<tokio::sync::oneshot::Sender<()>>);

impl DeployCommit {
    /// The activation is committed: record the deployment the project now serves.
    pub fn commit(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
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
        commit_served(state, project, version);
        return CallbackOutcome {
            result: Ok(()),
            committed: true,
        };
    };
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let mut run = cb(project.id.clone(), version, DeployCommit(Some(tx)));
    let mut committed = false;
    let mut listening = true;
    let result = loop {
        tokio::select! {
            r = &mut run => break r,
            signal = &mut rx, if listening => {
                listening = false; // sent, or the handle was dropped uncommitted
                if signal.is_ok() {
                    commit_served(state, project, version);
                    committed = true;
                }
            }
        }
    };
    let refused = result
        .as_ref()
        .is_err_and(|e| e.downcast_ref::<DeployRefused>().is_some());
    if committed && refused {
        tracing::error!(project_id = %project.id, version,
            "deploy callback refused AFTER its commit point; the activation stands");
    } else if !committed && !refused {
        commit_served(state, project, version);
        committed = true;
    }
    CallbackOutcome { result, committed }
}

/// Persist `project`'s new served deployment and apply it to the table. If the write fails, the
/// project's entry is dropped from the table and (best effort) the store, so neither keeps
/// pointing at the version just torn down: no entry is always safe (the VM answers), a stale one
/// is not.
fn commit_served(state: &AppState, project: &Project, version: u64) {
    let recorded = state.served_deployments.sync(&project.id, || {
        state
            .store
            .record_served_deployment(project, version)
            .map(Some)
    });
    match recorded {
        Ok(()) => info!(project_id = %project.id, version, "served deployment committed"),
        Err(e) => {
            tracing::error!(project_id = %project.id, version, error = %e,
                "recording the served deployment failed; the project takes the VM path");
            let _ = state.served_deployments.sync(&project.id, || {
                state
                    .store
                    .remove_served_deployment(&project.id)
                    .map(|_| None)
            });
        }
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

/// Rebuild `table` from the store (server boot). A store error leaves the table empty (every
/// project takes the VM path) and is returned.
pub fn rebuild_served_deployments(
    store: &Store,
    table: &ServedDeployments,
) -> anyhow::Result<usize> {
    table.rebuild(|| store.list_served_deployments())
}
