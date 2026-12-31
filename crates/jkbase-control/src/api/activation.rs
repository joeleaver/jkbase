//! Activating a built deployment: pre-activation checks, the atomic `live` swap and
//! schedule reconciliation.

use super::*;

/// What an activation commits besides the tree itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivationKind {
    /// A real deploy (raw upload or build): also commits the tree's slow set and access map.
    Deploy,
    /// A schema push: the LIVE tree cloned with a new schema. Leaves the committed slow set and
    /// the access map in force alone — the clone carries whatever sidecars the live version had,
    /// which after a rollback are an older deploy's; only a real deploy may move the slow set, or
    /// widen the map.
    SchemaPush,
}

pub(super) async fn activate_deployment(
    state: &AppState,
    project: &mut Project,
    staged: &std::path::Path,
    kind: ActivationKind,
) -> anyhow::Result<Activated> {
    // Next version = one past the HIGHEST ever allocated, not `current_version + 1`: after a
    // rollback (v7 → v5) the latter is v6 — a retained version whose dir this deploy would
    // overwrite, or (refused) delete while its history row stayed, 404ing a later rollback to it.
    // The store's high-water mark also covers versions an undone refusal dropped from history;
    // the recorded max seeds it for projects that predate it.
    let newest_recorded = state
        .store
        .list_deployments(&project.id)?
        .first()
        .map(|d| d.version);
    let floor = project.current_version.max(newest_recorded).unwrap_or(0);
    let version = state.store.allocate_deploy_version(&project.id, floor)?;

    let deploy_path = state
        .deploy_dir
        .join(&project.id)
        .join("deployments")
        .join(format!("v{version}"));
    if let Some(parent) = deploy_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_dir_all(&deploy_path).await;
    // Same-filesystem move (staging lives under deploy_dir); recursive-copy
    // fallback covers the rare cross-filesystem case, cleaning a partial v{N} if
    // it fails mid-copy.
    if tokio::fs::rename(staged, &deploy_path).await.is_err() {
        if let Err(e) = copy_dir_recursive(staged, &deploy_path) {
            let _ = tokio::fs::remove_dir_all(&deploy_path).await;
            return Err(anyhow::anyhow!("cross-filesystem stage copy failed: {e}"));
        }
        let _ = tokio::fs::remove_dir_all(staged).await;
    }

    // Before anything on the host reads the tree (rootfs extraction below follows
    // `_servers/*.tar.gz`): no tenant-planted symlinks in the platform sidecars.
    if let Err(e) = validate_deployment_tree(&deploy_path) {
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e);
    }

    // Extract server rootfs tarballs so the VM doesn't have to (saves tmpfs RAM), then
    // re-validate: extraction is the one host step that ADDS tenant-shaped entries to the tree.
    if let Err(e) = extract_server_rootfs(&deploy_path.join("_servers"))
        .and_then(|()| validate_deployment_tree(&deploy_path))
    {
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e);
    }

    // Storage hard cap (`deploy_exceeds_cap`): the would-be-live RESERVED footprint — content
    // images + data disks at their full size + object store + THIS version only, NOT the retained
    // rollback history (bounded by a deployment count, not the cap). Measured before the `live`
    // symlink is repointed, so a deploy whose live footprint fits is never refused by old versions
    // still on disk; a non-growing deploy of an already-over-cap project still ships. Reject +
    // remove the just-unpacked artifacts so a rejected deploy leaves no orphan bytes. A deploy that
    // fits only without the project's layer caches drops them, but only once the precheck below
    // has passed, so a deploy refused for another reason keeps them.
    let shed_layer_caches = match storage_cap(state, &project.id, &deploy_path) {
        Ok(verdict) => verdict == CapVerdict::FitsWithoutLayerCaches,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&deploy_path).await;
            return Err(e);
        }
    };

    // Server-side refusals run HERE — against the new tree, before `live` moves and before any
    // domain/schedule/history side effect — so a refused deploy leaves the project wholly on its
    // previous version. Checking after the swap (inside `deploy_callback`) left `live` on the
    // refused tree: the old VM kept running, but the next wake/restart/resume booted the refused
    // version (e.g. an [R4] tier flip ⇒ an empty co-located DB beside the real dedicated one).
    // Removed like a quota rejection, so it leaves no orphan bytes.
    if let Err(e) = precheck_deployment(state, &project.id, &deploy_path).await {
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e);
    }
    // A deploy's slow set and access map, read and validated now so a bad one refuses the deploy
    // before anything moves; they take effect below. A schema push never reads them.
    let (slow_set, access) = match kind {
        ActivationKind::Deploy => match read_storage_sidecars(&deploy_path) {
            Ok((slow, access)) => (Some(slow), Some(access)),
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&deploy_path).await;
                return Err(e);
            }
        },
        ActivationKind::SchemaPush => (None, None),
    };
    let layer_cache_note = if shed_layer_caches {
        match shed_layer_caches_to_fit(state, &project.id, &deploy_path).await {
            Ok(note) => Some(note),
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&deploy_path).await;
                return Err(e);
            }
        }
    } else {
        None
    };

    // Atomically repoint `live`: symlink to a temp name then rename over it (rename is
    // atomic on the same dir). A plain remove+symlink leaves a window where `live` is
    // absent, which a concurrent wake reads as "no deployed content" and would wrongly
    // mark the project NeedsRedeploy.
    let proj_dir = state.deploy_dir.join(&project.id);
    let live_link = proj_dir.join("live");
    // What to restore if the deploy callback refuses after the swap (see below).
    let with_slow = slow_set.is_some();
    let mut before = match PreActivation::capture(state, project, &live_link, true, with_slow).await
    {
        Ok(b) => b,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&deploy_path).await;
            return Err(e);
        }
    };
    // The served deployment goes BEFORE `live` moves (see `served.rs`): from the swap to the
    // commit point the project has no entry, so nothing (a restart included) can pair the old
    // entry with the new `live`. A failed withdrawal refuses the deploy, nothing swapped.
    if let Err(e) = before.withdraw_served(state, &project.id) {
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e);
    }
    // The access map narrows before `live` moves, so that no failure from here on leaves the old,
    // wider one over the new tree (`store::access_map`). One that can't be staged refuses the
    // deploy, nothing swapped.
    let staged = match &access {
        Some(map) => state.store.stage_access(project, version, map),
        None => state.store.stage_same_access(project, version),
    };
    if let Err(e) = staged {
        before.reinstate_served(state, project);
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e.context("stage the deploy's access map"));
    }
    before.staged_access = Some(version);
    if let Err(e) = swap_live(&proj_dir, &deploy_path).await {
        before.unstage_access(state, project);
        before.reinstate_served(state, project);
        let _ = tokio::fs::remove_dir_all(&deploy_path).await;
        return Err(e.into());
    }

    *project = state.store.activate_version(project, version)?;

    // Reconcile domains declared in the deploy into the registry (subdomains we
    // own go Active; custom domains start Pending until DNS-TXT verified). Never
    // routes an unverified host. Best-effort: a taken/foreign host is skipped.
    reconcile_deploy_domains(state, project, &deploy_path).await;
    let _ = refresh_domain_cache(state, &project.id);

    // Reconcile function cron schedules declared in the deploy into the durable
    // registry (replace-on-redeploy, preserving last_run so cadence/catch-up
    // survive). The host scheduler reads this registry as source of truth.
    reconcile_deploy_schedules(state, project, &deploy_path);

    // Record version history and prune old artifacts so disk usage stays bounded.
    // `layer_digests` pins the tenant app-layer digests this version references (for
    // future content-store GC; shared base/runtime layers are platform-owned).
    state.store.save_deployment(&crate::store::DeploymentMeta {
        project_id: project.id.clone(),
        version,
        created_at: auth::timestamp(),
        layer_digests: collect_app_layer_digests(&deploy_path),
    })?;

    // The slow set moves HERE, last before the callback's commit point, and only on a deploy: a
    // rollback or a schema push leaves it, and a deploy refused before its commit point is undone
    // with the previous set put back (past it, the new set stands with the new `live`). If the
    // store won't take it, the deploy is undone like a refusal rather than left live with the OLD
    // set in force (its writes would land in the wrong tier, unnoticed).
    if let Some(set) = &slow_set
        && let Err(e) = state.store.set_project_slow_set(&project.id, set)
    {
        undo_refused(state, project, before, version, &deploy_path).await;
        return Err(e.context("commit the deploy's slow storage set"));
    }

    info!(
        project_id = %project.id,
        version,
        "deployment activated"
    );

    // The commit point is inside the callback (see `run_deploy_callback`): the served deployment
    // is recorded there, not at the swap above, which a refusal still reverts.
    let outcome = run_deploy_callback(state, project, version).await;
    if let Err(e) = outcome.result {
        // A refusal from the callback means it bailed before touching the runtime (e.g. the
        // owner-host gate flipped since the precheck, or a wake/hibernate outlasted its wait):
        // the old VM still runs the old tree, so put `live` and the store back on it rather than
        // let the next wake boot the refused one. Any other error is past teardown: the new tree
        // stays live (its metadata image may already be rebuilt — see the precheck comment).
        if !outcome.committed && is_refusal(&e) {
            undo_refused(state, project, before, version, &deploy_path).await;
        } else {
            // Committed (past teardown): bounded like a success, or a tenant could pile up
            // unpruned versions with deploys that fail on purpose (shared-disk DoS).
            prune_deployments(state, &project.id, version);
        }
        return Err(e);
    }
    // Pruned only once the version is committed, so a refusal undone above pruned nothing.
    prune_deployments(state, &project.id, version);

    Ok(Activated {
        version,
        layer_cache_note,
    })
}

/// Put the project back on its previous version after the swap (`live`, the store, schedules,
/// the slow set) and drop the refused one. If `live` can't be put back, the refused version
/// stays live with its history row, consistent with `live` (see [`PreActivation::restore`]).
async fn undo_refused(
    state: &AppState,
    project: &mut Project,
    before: PreActivation,
    version: u64,
    deploy_path: &std::path::Path,
) {
    if before.restore(state, project).await {
        let _ = state.store.remove_deployment(&project.id, version);
        let _ = tokio::fs::remove_dir_all(deploy_path).await;
        info!(project_id = %project.id, version,
            "refused deploy undone; previous version stays live");
    }
}

/// A deployment that went live.
#[derive(Debug)]
pub(super) struct Activated {
    pub(super) version: u64,
    /// Set when the project's layer caches were dropped so the deploy fits its storage quota:
    /// the note for the build record.
    pub(super) layer_cache_note: Option<String>,
}

/// The storage cap's verdict on a deploy that may go ahead.
#[derive(Debug, PartialEq, Eq)]
enum CapVerdict {
    Fits,
    /// Over the cap only because of the project's layer caches: they must go first.
    FitsWithoutLayerCaches,
}

/// Check `deploy_path` against the project's storage cap: `Err` ([`QuotaExceeded`]) when it is
/// refused even without the project's layer caches.
fn storage_cap(
    state: &AppState,
    project_id: &str,
    deploy_path: &std::path::Path,
) -> anyhow::Result<CapVerdict> {
    let (data_dir, cap) = cap_inputs(state, project_id)?;
    let Some(footprint) =
        jkbase_common::storage::deploy_exceeds_cap(data_dir, project_id, deploy_path, cap)
    else {
        return Ok(CapVerdict::Fits);
    };
    // Dropping the caches lowers the footprint and the live one alike, so the deploy fits once
    // they are gone iff what is left is within the cap (`deploy_exceeds_cap`'s rule).
    if let Some(caches) = &state.layer_caches {
        let held = caches.footprint_bytes(project_id);
        if held > 0 && footprint.saturating_sub(held) <= cap {
            return Ok(CapVerdict::FitsWithoutLayerCaches);
        }
    }
    Err(over_cap(data_dir, project_id, deploy_path, footprint, cap))
}

/// Drop the project's layer caches so `deploy_path` fits its storage cap, and check again (the
/// authoritative check; the caches may have changed since [`storage_cap`]). Returns the note for
/// the build record.
async fn shed_layer_caches_to_fit(
    state: &AppState,
    project_id: &str,
    deploy_path: &std::path::Path,
) -> anyhow::Result<String> {
    let (data_dir, cap) = cap_inputs(state, project_id)?;
    let dropped = match &state.layer_caches {
        Some(caches) => caches.drop_all(project_id).await,
        None => 0,
    };
    info!(project_id, dropped, cap,
          "layer caches dropped: the deploy fits its storage quota only without them");
    if let Some(footprint) =
        jkbase_common::storage::deploy_exceeds_cap(data_dir, project_id, deploy_path, cap)
    {
        return Err(over_cap(data_dir, project_id, deploy_path, footprint, cap));
    }
    Ok(format!(
        "layer cache not kept: storage quota (the deploy fits the project's {} only without it; \
         the next build of each Dockerfile target starts cold)",
        gib(cap)
    ))
}

fn cap_inputs<'a>(state: &'a AppState, project_id: &str) -> anyhow::Result<(&'a std::path::Path, u64)> {
    let cap = state.store.get_quota(project_id)?.storage_bytes_max;
    let data_dir = state.deploy_dir.parent().unwrap_or(&state.deploy_dir);
    Ok((data_dir, cap))
}

fn over_cap(
    data_dir: &std::path::Path,
    project_id: &str,
    deploy_path: &std::path::Path,
    footprint: u64,
    cap: u64,
) -> anyhow::Error {
    use jkbase_common::storage::{DiskGrowth, data_disks_reserved_bytes};
    if let Some(growth) = DiskGrowth::of_deploy(data_dir, project_id, deploy_path) {
        return QuotaExceeded(disk_too_large(&growth, footprint, cap)).into();
    }
    let disks = data_disks_reserved_bytes(data_dir, project_id);
    QuotaExceeded(format!(
        "storage quota exceeded: deploy would use {footprint} bytes (of which data disks \
         reserve {disks} at their full size), cap is {cap}"
    ))
    .into()
}

/// Why a deploy that makes a data disk larger is refused: what it asks for, what else is reserved,
/// and the cap.
fn disk_too_large(growth: &jkbase_common::storage::DiskGrowth, footprint: u64, cap: u64) -> String {
    let mib = |bytes: u64| bytes.div_ceil(1 << 20);
    // The app's disk; or the dedicated database's, when that one alone grows.
    let ask = match growth.app_bytes {
        0 => &growth.database,
        _ => &growth.app,
    };
    let sizes: Vec<String> = [("volumes", ask.volumes_mib), ("database", ask.database_mib)]
        .iter()
        .filter_map(|(table, size)| size.map(|mib| format!("[{table}] size {mib} MiB")))
        .collect();
    let sizes = match sizes.is_empty() {
        true => "the default size".to_string(),
        false => sizes.join(" + "),
    };
    let asked = ask.mib();
    let others = mib(footprint).saturating_sub(asked);
    let database = match growth.database_bytes {
        b if b > 0 && growth.app_bytes > 0 => format!(
            " (of which {} MiB for the database's own disk to grow)",
            mib(b)
        ),
        _ => String::new(),
    };
    format!(
        "storage quota exceeded: this deploy asks for a data disk of {asked} MiB ({sizes}), which \
         counts at its full size; everything else in the project reserves {others} MiB{database}; \
         the cap is {} MiB. Set a smaller `size`, free some storage, or have the quota raised.",
        cap >> 20
    )
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// Atomically repoint `{proj_dir}/live` at `target`: symlink to a temp name then rename over it
/// (rename is atomic on the same dir). A plain remove+symlink leaves a window where `live` is
/// absent, which a concurrent wake reads as "no deployed content" and would wrongly mark the
/// project NeedsRedeploy.
pub(super) async fn swap_live(proj_dir: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    let tmp_link = proj_dir.join(".live.swap");
    let _ = tokio::fs::remove_file(&tmp_link).await;
    tokio::fs::symlink(target, &tmp_link).await?;
    tokio::fs::rename(&tmp_link, proj_dir.join("live")).await
}

/// What a `live` swap replaced, to put back when the deploy callback REFUSES after it (nothing on
/// the runtime touched, so the old VM still serves the old tree). Declared domains the refused
/// version claimed stay claimed, as on a rollback (claims are additive; an Active subdomain just
/// routes to the old tree).
pub(super) struct PreActivation {
    live: Option<PathBuf>,
    version: Option<u64>,
    state: crate::store::ProjectState,
    /// The schedule registry as it was (`None` when the caller doesn't reconcile schedules):
    /// restored verbatim, so `last_run` cadence survives the refused version's reconcile.
    schedules: Option<Vec<crate::store::ScheduleRecord>>,
    /// The served deployment [`withdraw_served`](Self::withdraw_served) took before the swap,
    /// put back only once `live` and `current_version` are back on its version.
    served: Option<ServedDeployment>,
    /// The slow-set row as it was, undecoded (`None` when the caller never changes the set: a
    /// rollback or a schema push). Raw, so a stored row that no longer decodes neither blocks the
    /// deploy that replaces it nor stops its undo from putting it back.
    slow_set: Option<crate::store::SlowSetRow>,
    /// The version whose access map the caller staged. Dropping that puts the old map back, so it
    /// comes after everything the staged one narrowed for: `live`, `current_version`, the slow set.
    pub(super) staged_access: Option<u64>,
}

impl PreActivation {
    /// `with_schedules` / `with_slow_set`: also capture the schedule registry / the slow-set row,
    /// for a caller that changes them. Errs only when the slow-set row can't be read — before
    /// anything has moved, so the deploy fails rather than risk an undo that can't put it back.
    pub(super) async fn capture(
        state: &AppState,
        project: &Project,
        live_link: &std::path::Path,
        with_schedules: bool,
        with_slow_set: bool,
    ) -> anyhow::Result<Self> {
        let slow_set = if with_slow_set {
            Some(state.store.project_slow_set_row(&project.id)?)
        } else {
            None
        };
        Ok(Self {
            live: tokio::fs::read_link(live_link).await.ok(),
            version: project.current_version,
            state: project.state,
            schedules: with_schedules.then(|| {
                state
                    .store
                    .list_schedules_for_project(&project.id)
                    .unwrap_or_default()
            }),
            served: None,
            slow_set,
            staged_access: None,
        })
    }

    /// Withdraw the project's served deployment ahead of the `live` swap (see `served.rs`),
    /// keeping it to reinstate on a refusal. `Err`: don't swap.
    pub(super) fn withdraw_served(
        &mut self,
        state: &AppState,
        project_id: &str,
    ) -> anyhow::Result<()> {
        self.served = withdraw_served(state, project_id)?;
        Ok(())
    }

    /// Put the withdrawn entry back (the swap didn't happen, or was undone).
    pub(super) fn reinstate_served(&mut self, state: &AppState, project: &Project) {
        if let Some(entry) = self.served.take() {
            reinstate_served(state, project, entry);
        }
    }

    /// Drop the staged access map (the swap didn't happen, or was undone). If that fails, the map
    /// stays narrowed by it until the next deploy.
    pub(super) fn unstage_access(&mut self, state: &AppState, project: &Project) {
        if let Some(version) = self.staged_access.take()
            && let Err(e) = state.store.unstage_access(project, version)
        {
            tracing::warn!(project_id = %project.id, version, error = format!("{e:#}"),
                "refused deploy: stored files stay as private as it asked until the next deploy");
        }
    }

    /// Put `live` (removed if there was none), `current_version`, state, schedules and the served
    /// deployment back. Returns false — leaving the store as-is, consistent with the
    /// still-swapped `live`, and the project with no served entry — when `live` can't be
    /// restored. The served entry comes back only once `current_version` is stored on its version
    /// again, so every moment of the undo keeps it absent or matching `live`. The old access map
    /// comes back only once the old slow set has: the refused version's set may take a prefix that
    /// map has public, and no key may be slow and public at once. Only the swap's own `Active` is
    /// reverted: a wake/hibernate may have written the state since.
    pub(super) async fn restore(mut self, state: &AppState, project: &mut Project) -> bool {
        let proj_dir = state.deploy_dir.join(&project.id);
        let restored = match &self.live {
            Some(prev) => swap_live(&proj_dir, prev).await,
            None => match tokio::fs::remove_file(proj_dir.join("live")).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                r => r,
            },
        };
        if let Err(e) = restored {
            tracing::error!(project_id = %project.id, error = %e,
                "refused deploy: failed to restore `live` — the refused version stays live");
            return false;
        }
        let slow_restored = match &self.slow_set {
            None => true,
            Some(prev) => match state.store.restore_project_slow_set_row(&project.id, prev) {
                Ok(()) => true,
                Err(e) => {
                    tracing::error!(project_id = %project.id, error = %e,
                        "refused deploy: failed to restore the slow set; stored files stay as \
                         private as it asked until the next deploy");
                    false
                }
            },
        };
        match (state.store).undo_activation(project, self.version, self.state) {
            Ok(fresh) => {
                *project = fresh;
                if slow_restored {
                    self.unstage_access(state, project);
                }
                self.reinstate_served(state, project);
            }
            Err(e) => tracing::error!(project_id = %project.id, error = %e,
                "refused deploy: failed to restore current_version"),
        }
        if let Some(prev) = self.schedules {
            for cur in state
                .store
                .list_schedules_for_project(&project.id)
                .unwrap_or_default()
            {
                let _ = state.store.remove_schedule(&project.id, &cur.function);
            }
            for rec in &prev {
                let _ = state.store.save_schedule(rec);
            }
        }
        true
    }
}

/// Reconcile domains declared in a deploy (per-site `domain` in `_sites.json`
/// and legacy project-level `_domains.json`) into the DOMAINS registry. Owned
/// subdomains become Active; custom domains are claimed Pending (never routed
/// until verified). Hosts already owned by another project are left untouched.
#[derive(serde::Deserialize)]
struct DeclaredSchedule {
    function: String,
    cron: String,
}

/// Reconcile inline `[functions.NAME] schedule` crons (shipped as `_schedules.json`)
/// into the durable registry. Replace-on-redeploy: upsert declared schedules
/// (preserving `last_run` so we don't replay catch-up or reset cadence), and prune
/// schedules for functions removed/renamed in this deploy. Invalid cron expressions
/// are rejected at write time so the scheduler loop never holds an unparseable cron.
fn reconcile_deploy_schedules(state: &AppState, project: &Project, deploy_path: &std::path::Path) {
    use std::str::FromStr;

    let declared: Vec<DeclaredSchedule> =
        std::fs::read_to_string(deploy_path.join("_schedules.json"))
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();

    let existing = state
        .store
        .list_schedules_for_project(&project.id)
        .unwrap_or_default();
    let declared_names: std::collections::HashSet<&str> =
        declared.iter().map(|d| d.function.as_str()).collect();

    for d in &declared {
        // The `cron` crate is 6-field (field 0 = seconds); a 5-field UNIX expr is
        // left-padded with "0 " to fire at second 0. Must match the loop's parser.
        if cron::Schedule::from_str(&format!("0 {}", d.cron)).is_err() {
            tracing::warn!(project = %project.id, function = %d.function, cron = %d.cron,
                "skipping invalid cron expression");
            continue;
        }

        // Preserve last_run on an unchanged redeploy; reseed to now when the cron
        // changes or the schedule is new (so we never replay from epoch 0).
        let prior = existing.iter().find(|e| e.function == d.function);
        let last_run = match prior {
            Some(p) if p.cron == d.cron => p.last_run,
            _ => Some(auth::timestamp()),
        };

        let rec = crate::store::ScheduleRecord {
            project_id: project.id.clone(),
            function: d.function.clone(),
            cron: d.cron.clone(),
            last_run,
        };
        if let Err(e) = state.store.save_schedule(&rec) {
            tracing::warn!(project = %project.id, function = %d.function, error = %e,
                "failed to persist schedule");
        }
    }

    // Prune schedules for functions no longer declared.
    for e in &existing {
        if !declared_names.contains(e.function.as_str()) {
            let _ = state.store.remove_schedule(&project.id, &e.function);
        }
    }
}
