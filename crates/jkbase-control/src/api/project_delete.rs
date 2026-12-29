//! Project delete: the tombstoned, retried reap of everything a project id keys.
//!
//! Project ids are a GLOBAL first-come slug namespace and nearly every per-project resource is
//! keyed by the bare id, so state that survives a delete is inherited by the next tenant to
//! register the slug (a fresh deploy reopens `{id}.img`, the deploy path injects `{id}`'s
//! secrets, …). Delete therefore swaps the project row for a tombstone in one transaction
//! ([`Store::tombstone_project`]) BEFORE any cleanup; registration refuses a tombstoned id; and
//! the tombstone is cleared only when [`run_cleanup`] reports every step done. A failed
//! cleanup is logged loudly and retried by [`retry_pending_project_deletes`] (at boot and on a
//! timer, driven by the server). One that only has to wait for a time (a CDN zone, until no
//! resolver leads there any more) is gone on with the same way, and is no failure.

use super::*;
use crate::cdn::Retired;
use crate::project_gate::ProjectDrainGuard;
use jkbase_common::vm_role::{VmRole, vm_id};

/// How long delete waits for in-flight git pushes / object-store writes to leave the project's
/// write gate. A writer still reading its request aborts as soon as the drain starts; this
/// bounds one already writing (a `git receive-pack` of up to `PACK_MAX_BYTES`). On timeout the
/// cleanup fails — the tombstone stays and the retry drains again.
const WRITER_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How far a delete is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reaped {
    /// The id is free again.
    Wholly,
    /// Nothing failed; what is left can be done from about then on.
    Until(u64),
    /// Nor here; the platform admin has to end the CDN's hold first.
    Held,
    Failed,
}

/// Collects the failures of a cleanup pass; every step runs even after one fails, so a retry
/// has as little left to do as possible.
#[derive(Default)]
struct Failures(Vec<String>);

impl Failures {
    fn note<T, E: std::fmt::Display>(&mut self, step: &str, r: std::result::Result<T, E>) {
        if let Err(e) = r {
            self.0.push(format!("{step}: {e}"));
        }
    }

    /// `remove_dir_all`, where an already-absent tree counts as removed.
    async fn remove_tree(&mut self, step: &str, path: &FsPath) {
        match tokio::fs::remove_dir_all(path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.0.push(format!("{step} ({}): {e}", path.display())),
        }
    }

    fn into_result(self) -> std::result::Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self.0.join("; "))
        }
    }
}

/// Drain `id`'s write gate (P0-DEL-1) and evict its cached object store. Held across the whole
/// cleanup, so no git push or object-store write can land in a tree after it was removed (nor
/// recreate it). A drain that times out is a failed step; the other steps still run (a writer
/// that lands meanwhile only re-dirties what the retry, holding the drain, removes again).
async fn drain_writers(state: &AppState, id: &str, f: &mut Failures) -> Option<ProjectDrainGuard> {
    match state.project_gates.drain(id, WRITER_DRAIN_TIMEOUT).await {
        Ok(g) => {
            if let Some(os) = &state.objectstore {
                os.evict(id);
            }
            Some(g)
        }
        Err(e) => {
            f.note::<(), _>("write gate", Err(e));
            None
        }
    }
}

/// Every credential keyed by the id: env secrets, S3 + managed-DB access keys, the DB splice
/// secret and admin token, the jkbase-Auth signing + issuer keys, the git-push credential, the
/// backup data key.
/// Run first, so the deleted project's credentials stop working before anything else.
fn revoke_credentials(state: &AppState, id: &str, f: &mut Failures) {
    let s = &state.store;
    f.note("secrets", s.delete_all_secrets(id));
    f.note("object-store access keys", s.delete_all_access_keys(id));
    f.note("db access keys", s.delete_all_db_access_keys(id));
    f.note("db splice secret", s.delete_db_splice_secret(id));
    f.note("db admin token", s.delete_db_admin_token(id));
    // jkbase-Auth (P3): a recreated same-slug project must start with a fresh keypair and can't
    // inherit a prior tenant's issuer credential (P0-AUTH-3); old kids then fail closed.
    f.note("auth signing key", s.delete_signing_key(id));
    f.note("auth issuer keys", s.delete_all_issuer_keys(id));
    f.note("git-push credential", s.delete_repo_trigger(id));
    // Backups / slow tier: the host forgets the data key; a recreated same-slug project gets a
    // new one (keys are bound to the project's generation). Copies survive, wrapped to the
    // recovery key, only in control-store backups taken before this delete — so the keeper must
    // keep the newest such backup at least as long as the project's last retired copy, or those
    // copies become undecryptable before they expire.
    f.note("backup data key", s.delete_project_data_key(id));
    // Managed mail: a recreated same-slug project must not inherit mail domains (their DKIM keys)
    // or sending keys. The reconciler's next pass takes the domains' records out of DNS.
    f.note("mail domains", s.delete_all_mail_domains(id));
    f.note("mail keys", s.delete_all_mail_keys(id));
    // Outbound (M2): the approval, the ledger and the suppression list go with the project (a
    // recreated slug starts unapproved, with a new mail_id); the provisioner then deletes its
    // provider tenant and identities, from the provisioned row that outlives this.
    f.note("mail outbound", s.delete_mail_outbound(id));
    // Mail approval (MB2): a recreated slug needs approving again (it's tenant-bound anyway).
    f.note("mail approval", s.delete_mail_approval(id));
    // Inbound (M4): the signing secret and the ledger, so a recreated slug can neither verify
    // with nor read the old project's mail.
    f.note("mail inbound", s.delete_mail_inbound(id));
    // Managed mailboxes: the plane is bound to the project's incarnation anyway. That it was purged
    // stays on record, by its own id, for copies of its mail still on their way.
    f.note(
        "mailboxes",
        s.delete_mailbox_plane(id, crate::auth::timestamp()),
    );
    // DNS records and provider resources go on the next passes, not the next sweeps.
    state.mail.changed();
}

/// Everything else the control plane keeps per id: stored data (object-store root, managed-DB
/// backups, git bare repo, logs, build + deployment records) and bookkeeping (schedules,
/// metering, quota override + enforcement, admin-granted L4 egress override, DB tier, deploy
/// version high-water mark, served deployment, L4 port rows + transit secret, slow set, access
/// map).
///
/// `drained`: this pass holds the project's drained write gate (and knows the owner); without it
/// the object-store root is kept. `tenant_id`: who the slow tier's early deletions are charged to.
async fn purge_data(
    state: &AppState,
    id: &str,
    drained: bool,
    tenant_id: Option<&str>,
    f: &mut Failures,
) {
    let s = &state.store;
    let dd = data_dir(state);
    let root = dd.join("objectstore").join(id);
    match &state.objectstore {
        // The root's index is the only list of its slow-tier segments: the service hands them
        // to the remote-delete queue first, and keeps the root if it can't. Never without the
        // drain, which is what stops the mover (see `ObjectStoreHooks::release_root`); the
        // retry drains again.
        Some(os) if drained => f.note("object-store root", os.release_root(id, tenant_id).await),
        Some(_) => f.note::<(), _>(
            "object-store root",
            Err("kept: its writers and slow-tier mover were not drained, or its owner is unknown"),
        ),
        // No object-store service in this process (tests): nothing here can hold a slow segment.
        None => f.remove_tree("object-store root", &root).await,
    }
    // Managed-DB backups ([RB11]): catalog rows + blobs.
    f.note("db backup catalog", s.delete_all_db_backups(id));
    f.remove_tree("db backups", &dd.join("db-backups").join(id))
        .await;
    f.remove_tree("git bare repo", &crate::git_http::bare_repo_path(dd, id))
        .await;
    // Logs and usage rows are kept per VM id, so every role's go.
    for role in VmRole::ALL {
        let vm = vm_id(id, *role);
        f.note("logs", state.log_store.clear(&vm));
        f.note("usage", s.purge_usage(&vm));
    }
    match s.list_builds(id) {
        Ok(builds) => {
            for b in builds {
                f.note("build record", s.remove_build(id, b.build_id));
            }
        }
        Err(e) => f.note::<(), _>("build records", Err(e)),
    }
    match s.list_deployments(id) {
        Ok(deps) => {
            for d in deps {
                f.note("deployment record", s.remove_deployment(id, d.version));
            }
        }
        Err(e) => f.note::<(), _>("deployment records", Err(e)),
    }
    // Cron schedules, so the host scheduler stops firing.
    match s.list_schedules_for_project(id) {
        Ok(schedules) => {
            for sch in schedules {
                f.note("schedule", s.remove_schedule(id, &sch.function));
            }
        }
        Err(e) => f.note::<(), _>("schedules", Err(e)),
    }
    // The committed slow set (config, so a recreated slug starts with none). The early-deletion
    // ledger and the remote-delete queue are NOT per-project state: they outlive the project.
    f.note("slow set", s.delete_project_slow_set(id));
    f.note("access map", s.delete_project_access_map(id));
    f.note("quota override", s.remove_quota(id));
    f.note("quota status", s.remove_quota_status(id));
    // An admin-granted L4 egress override would otherwise hand a raised aggregate to the next
    // tenant to claim the slug — one they were never vetted for.
    f.note("l4 egress override", s.remove_l4_egress_limits(id));
    f.note("db deployed tier", s.delete_deployed_tier(id));
    f.note("deploy version hwm", s.delete_deploy_version_hwm(id));
    // The slow tier's confirmed index sequence. Backup items are NOT purged: they were retired
    // in the delete transaction, and the catalogue must outlive the project until the keeper
    // lets its copies go (a recreated slug never matches them: items carry the generation).
    f.note("index backup confirmation", s.delete_index_backup_confirmed(id));
    // Backstop: the tombstone already dropped it, in the same transaction as the row.
    f.note(
        "served deployment",
        state
            .served_deployments
            .sync(id, || s.remove_served_deployment(id).map(|_| None)),
    );
    // The operator's word on the static edge was about this project, not the slug's next one.
    let forget = || s.forget_static_edge(id);
    f.note(
        "static edge switch",
        match &state.static_edge {
            Some(switch) => switch.forget(id, forget),
            None => forget(),
        },
    );
    // The server teardown quarantines + frees the ports first (threat M1); these are the
    // backstop when it didn't run (no orchestrator) and are no-ops after it.
    f.note("l4 port allocations", s.remove_all_port_allocations(id));
    f.note("l4 transit secret", s.delete_l4_transit_secret(id));
}

/// The control-owned per-id state with no live VM involved: credentials + data. Create runs it
/// as defense-in-depth before claiming an id (state left by a delete from before tombstones).
pub(super) async fn purge_control_state(
    state: &AppState,
    id: &str,
) -> std::result::Result<(), String> {
    let mut f = Failures::default();
    revoke_credentials(state, id, &mut f);
    let drained = drain_writers(state, id, &mut f).await;
    // No project row (nor tombstone) names an owner here: the id is its own (`LedgerOwner::of`).
    purge_data(state, id, drained.is_some(), None, &mut f).await;
    f.into_result()
}

/// One full cleanup pass for a tombstoned id. Idempotent: every step treats "already gone" as
/// success, so a retry re-runs the whole list. `Ok` says how far the CDN zone is, the one step that
/// may have to wait though nothing failed.
async fn run_cleanup(state: &AppState, id: &str) -> std::result::Result<Retired, String> {
    let mut f = Failures::default();
    revoke_credentials(state, id, &mut f);
    // [R5] Drop any LIVE managed-DB relay now that its credentials are gone.
    if let Some(cb) = &state.db_revoke_callback {
        cb(DbRevokeScope::Project(id.to_string()));
    }
    let cdn = match super::cdn::finish_retiring(state, id).await {
        Ok(how_far) => how_far,
        Err(e) => {
            f.note::<(), _>("cdn zone", Err(e));
            Retired::Done
        }
    };
    // The row is already tombstoned, so a writer entering from here on fails its ownership
    // re-check; this waits out (or aborts) the ones already inside.
    let drained = drain_writers(state, id, &mut f).await;
    // Release every hostname (the primary included) so none routes to — or wakes — the dead
    // id. Conditional: a row another tenant has taken over since the listing is theirs.
    match state.store.list_domains_for_project(id) {
        Ok(domains) => {
            for d in domains {
                match state
                    .store
                    .remove_domain_if_owned(&d.host, &d.tenant_id, id)
                {
                    Ok(true) => deactivate_host(state, &d.host).await,
                    Ok(false) => {}
                    Err(e) => f.note::<(), _>(&format!("domain {}", d.host), Err(e)),
                }
            }
        }
        Err(e) => f.note::<(), _>("domains", Err(e)),
    }
    // And whatever else still leads to its VM, whose address is about to be freed.
    if let Some(rt) = &state.routing_table {
        jkbase_common::routing::drop_vm_routes(&mut *rt.write().await, id);
    }
    // Stop the VM(s), free IP/TAP + L4 ports, destroy the data disk(s), drop snapshots, and
    // remove the on-disk artifacts (content image, hosting tree, build dirs, caches).
    if let Some(cb) = &state.teardown_callback {
        f.note("vm teardown", cb(id.to_string()).await);
    }
    // Early deletions are charged to the owner at delete, which the tombstone records. Unreadable
    // ⇒ keep the object-store root rather than charge the wrong owner (as an undrained pass
    // does); everything else is purged, and the retry reads it again.
    let (release, tenant) = match state.store.get_project_tombstone(id) {
        Ok(tomb) => (drained.is_some(), tomb.and_then(|t| t.tenant_id)),
        Err(e) => {
            f.note::<(), _>("project tombstone", Err(e));
            (false, None)
        }
    };
    purge_data(state, id, release, tenant.as_deref(), &mut f).await;
    // A git push deferred behind a build must not rebuild the deleted id.
    state
        .pending_git_pushes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id);
    f.into_result().map(|()| cdn)
}

/// Run cleanup for a tombstoned id (caller holds its deploy lock) and clear the tombstone iff
/// every step is done.
pub(super) async fn finish_project_delete(state: &AppState, id: &str) -> Reaped {
    match run_cleanup(state, id).await {
        Ok(Retired::Until(until)) => {
            info!(project_id = %id, until, "project deleted; its CDN zone is being taken out of use, and the id stays tombstoned until it is");
            Reaped::Until(until)
        }
        Ok(Retired::Held) => {
            info!(project_id = %id, "project deleted; the CDN is held after a restore, and the id stays tombstoned until it is resumed");
            Reaped::Held
        }
        // First, so that a crash between the two can't free the name unnoticed.
        Ok(Retired::Done) => match super::cdn::name_is_freed(state, id)
            .and_then(|()| state.store.clear_project_tombstone(id))
        {
            Ok(_) => {
                info!(project_id = %id, "project deleted; all per-project state reaped");
                Reaped::Wholly
            }
            Err(e) => {
                tracing::error!(project_id = %id, error = %e,
                    "project cleanup succeeded but its tombstone could not be cleared; the id stays reserved until a retry clears it");
                Reaped::Failed
            }
        },
        Err(errors) => {
            let attempts = state
                .store
                .get_project_tombstone(id)
                .ok()
                .flatten()
                .map(|t| t.failed_attempts + 1)
                .unwrap_or(1);
            tracing::error!(project_id = %id, attempts, errors = %errors,
                "PROJECT DELETE CLEANUP FAILED: the id stays tombstoned (unregistrable) and cleanup will be retried");
            if let Err(e) = state.store.record_tombstone_failure(id, &errors) {
                tracing::error!(project_id = %id, error = %e, "failed to record the cleanup failure");
            }
            Reaped::Failed
        }
    }
}

/// Retry cleanup for every tombstoned id (a delete whose cleanup failed, or one interrupted by
/// a crash). The server runs this at boot and on a timer. Ids whose deploy lock is held (their
/// delete is still running) are skipped this round. Returns how many ids remain tombstoned,
/// without those that only wait for a time to come.
pub async fn retry_pending_project_deletes(state: &Arc<AppState>) -> usize {
    let tombs = match state.store.list_project_tombstones() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "cannot list project tombstones; delete cleanup retries skipped");
            return 0;
        }
    };
    let mut remaining = 0;
    for t in tombs {
        let Some(_guard) = DeployLockGuard::try_acquire_for_cleanup(state, &t.project_id) else {
            remaining += 1;
            continue;
        };
        info!(project_id = %t.project_id, failed_attempts = t.failed_attempts, "retrying project delete cleanup");
        if finish_project_delete(state, &t.project_id).await == Reaped::Failed {
            remaining += 1;
        }
    }
    remaining
}
