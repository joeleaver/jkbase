//! Tearing VMs and projects down: full project teardown, dropping a
//! dedicated DB (and its sibling VM), and the force-stop path every failed lifecycle step falls
//! back to.

use crate::data_disk::release_data_disk;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::{PlatformState, VmLifecycle, settle_superseded_hibernate, unix_now};
use crate::tap::{teardown_mail_slot, teardown_tap};
use crate::vm_runtime::reap_firecracker;
use crate::{handoff, vm_identity};
use anyhow::Result;
use jkbase_common::vm_paths;
use jkbase_control::store::{ProjectState, VmAllocation};
use jkbase_substrate::SubstrateError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

/// Fully reap a deleted project (the `teardown_callback` control invokes from
/// `DELETE /projects/{id}`): stop the VM, free its IP/TAP allocation, drop its
/// snapshot, and remove every on-disk artifact. Idempotent; every step runs even after one
/// fails, and any failure is returned so the control plane keeps the id tombstoned
/// (unregistrable) and retries — never reported as reaped while tenant state survives.
pub(crate) async fn handle_teardown(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
) -> Result<()> {
    // Reap under the platform lock, but only once no wake/hibernate, nor the deploy a wake
    // without an allocation runs, is mid-flight for this project: those drop the lock during the slow VM op, and destroying the disk
    // under a live restoring VM would free a loop device another project could reuse
    // (silent corruption). Wait it out (bounded ~30s), then do stop + release + destroy
    // in ONE locked section so a new wake can't interleave (it needs the lock to set
    // Waking). Still in flight after the wait ⇒ touch nothing and fail: the id stays
    // tombstoned and the retry tries again.
    let mut errors: Vec<String> = Vec::new();
    let (alloc, data_dir) = {
        let mut attempt = 0;
        loop {
            let mut plat = platform.lock().await;
            if matches!(
                plat.vm_states.get(project_id),
                Some(VmLifecycle::Waking) | Some(VmLifecycle::Hibernating)
            ) || plat.deploying.contains(project_id)
            {
                plat.sleeps.call_off(project_id);
                drop(plat);
                if attempt >= 150 {
                    anyhow::bail!("a wake/hibernate of {project_id} is still in flight; nothing torn down");
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            if let Some(mut vm) = plat.vms.remove(project_id) {
                note(&mut errors, "vm stop", vm.stop().await);
            }
            plat.vm_incarnations.retire(project_id);
            // Force-kill ANY Firecracker for this project — including one a wake that
            // outlasted our wait-loop hasn't yet recorded in `vms` — BEFORE we destroy
            // the disk, so `destroy()` can never detach a loop device a live VM still
            // maps (which another project could then be handed = corruption). The wake,
            // finding its FC dead, fails and its guard releases. If one survives, the disk
            // must NOT be destroyed under it: stop here and let the retry try again.
            if let Err(e) = reap_firecracker(project_id).await {
                anyhow::bail!("firecracker: {e}; disk and allocation left for the retry");
            }
            // The project is being deleted: drop its re-adoption record so a surviving FC
            // can't be re-adopted on a later start (remove_project_artifacts also nukes
            // run/{id} below; this is the explicit, lock-held removal beside disk_tokens).
            handoff::remove(&plat.data_dir.join("run"), project_id);
            // Release the data-disk lease + destroy the disk (detach loop device,
            // remove the image + holder record) as part of reaping the project.
            release_lease_or_keep(&mut plat, project_id, &mut errors, "data disk lease").await;
            let dd = plat.data_disk.clone();
            note(&mut errors, "data disk", dd.destroy(project_id).await);
            plat.vm_states.remove(project_id);
            plat.vm_rootfs_hashes.remove(project_id);
            // A wake-failure backoff must not carry over to the next owner of the id.
            plat.wake_failures.remove(project_id);
            let alloc = match plat.store.get_vm_allocation(project_id) {
                Ok(a) => a,
                Err(e) => {
                    note::<(), _>(&mut errors, "vm allocation read", Err(e));
                    None
                }
            };
            let r = plat.store.remove_snapshot_meta(project_id);
            note(&mut errors, "snapshot meta", r);
            let r = plat.store.remove_vm_allocation(project_id);
            note(&mut errors, "vm allocation", r);
            // Free the project's L4 public ports, quarantining each so a stale client of the
            // torn-down tenant can't later be admitted into a reused port's new owner
            // [threat M1]. (The edge socket + firewall teardown land with the runtime relay.)
            match plat.store.list_port_allocations_for_project(project_id) {
                Ok(ports) => {
                    for port in ports {
                        let r = plat.store.quarantine_port(port.external_port, unix_now());
                        note(&mut errors, "l4 port quarantine", r);
                    }
                    let r = plat.store.remove_all_port_allocations(project_id);
                    note(&mut errors, "l4 port allocations", r);
                }
                // Leave the rows: removing them unquarantined would hand a stale client's port
                // straight to its next owner. The retry quarantines + frees them.
                Err(e) => note::<(), _>(&mut errors, "l4 port allocations", Err(e)),
            }
            let r = plat.store.delete_l4_transit_secret(project_id);
            note(&mut errors, "l4 transit secret", r);
            break (alloc, plat.data_dir.clone());
        }
    };

    // (The Firecracker was reaped and confirmed dead under the lock above.) Drop its TAP.
    if let Some(a) = alloc {
        note(&mut errors, "tap", teardown_tap(&a.tap_device).await);
    }
    note(
        &mut errors,
        "artifacts",
        remove_project_artifacts(&data_dir, project_id).await,
    );
    // Reap the project's other VMs, if any — handle, Firecracker, data disk, lease, snapshot, IP/TAP
    // allocation, and on-disk artifacts. Unconditional + idempotent: a co-located or DB-less project
    // has no `.db` VM, so every step no-ops; this also cleans up a project that toggled
    // dedicated→colocated (or a half-built dedicated deploy) leaving a stale DB VM behind. Without
    // it, deleting a dedicated project leaks its whole DB VM.
    for role in vm_identity::VmRole::ALL {
        match role {
            vm_identity::VmRole::App => {} // the one reaped above
            vm_identity::VmRole::Db => note(
                &mut errors,
                "db vm",
                teardown_db_vm_sibling(project_id, platform).await,
            ),
            vm_identity::VmRole::Mail => note(
                &mut errors,
                "mail vm",
                crate::mail_vm::teardown(platform, project_id).await,
            ),
        }
    }
    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    info!(project = %project_id, "project torn down");
    Ok(())
}

/// Release `id`'s data-disk lease, if this host holds one. On failure the token is put back,
/// so the retry releases it again — dropping it would leave the lease held with nothing left
/// to release it, and the next owner of the slug could never fence its disk.
async fn release_lease_or_keep(
    plat: &mut PlatformState,
    id: &str,
    errors: &mut Vec<String>,
    step: &str,
) {
    if let Some(token) = plat.disk_tokens.remove(id) {
        let ls = plat.lease.clone();
        if let Err(e) = ls.release(&token).await {
            errors.push(format!("{step}: {e}"));
            plat.disk_tokens.insert(id.to_string(), token);
        }
    }
}

/// Record a failed teardown step (`step: error`) and carry on: every step runs regardless.
fn note<T, E: std::fmt::Display>(
    errors: &mut Vec<String>,
    step: &str,
    r: std::result::Result<T, E>,
) {
    if let Err(e) = r {
        errors.push(format!("{step}: {e}"));
    }
}

/// The tenant's explicit drop of its dedicated DB (`DELETE /projects/{id}/db/dedicated`; the
/// control plane holds the per-project deploy lock around this). Reaps the sibling DB VM and its
/// `{id}.db.img` disk; the app VM and its disk (where a co-located DB lives) are never touched.
///
/// Unlike project teardown, the project lives on — DB wakes (gateway / `*.db` edge / console /
/// backup executors) keep arriving, and a wake-path cold boot runs `boot_db_vm` outside the deploy
/// lock. Destroying the disk under a boot that has fenced it but not yet started Firecracker would
/// let that FC boot on a freed loop device another project may since hold (cross-tenant write);
/// freeing the allocation under a boot that already read it would hand its IP/TAP to another VM.
/// So the reap happens in ONE locked section (no new wake can begin) and only when:
/// - no wake/hibernate of the DB VM is mid-flight (`Waking`/`Hibernating` — set and cleared only by
///   that driver, which holds the allocation from before its fence to its commit), waited out;
/// - no `boot_db_vm` is in flight ([`PlatformState::db_boots`]), likewise waited out;
/// - and the DISK LEASE is ours — the running DB VM's token (then nothing else can be fencing), or
///   one we acquire now (any fence in flight holds it ⇒ `LeaseHeld`). The lease is the actual
///   fence-exclusion invariant; the two checks above keep the allocation safe.
///
/// Anything still mid-flight after the wait ⇒ `Busy` with nothing touched (retryable 409).
pub(crate) async fn drop_dedicated_db(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
) -> Result<jkbase_control::api::DbDropOutcome> {
    use jkbase_control::api::DbDropOutcome;
    let db_id = vm_identity::vm_id(project_id, vm_identity::VmRole::Db);
    let (alloc, data_dir, mut errors) = {
        let Some(mut plat) = lock_when_db_vm_idle(platform, &db_id).await else {
            return Ok(DbDropOutcome::Busy);
        };
        let present = plat.vms.contains_key(&db_id)
            || plat.store.get_vm_allocation(&db_id)?.is_some()
            || plat.data_disk.exists(&db_id).await.unwrap_or(false);
        if !present {
            return Ok(DbDropOutcome::NothingToDrop);
        }
        // Not running on our token ⇒ take the lease ourselves for the destroy, or stand down.
        let own_token = if plat.disk_tokens.contains_key(&db_id) {
            None
        } else {
            let (ls, hid) = (plat.lease.clone(), plat.host_id.clone());
            match ls.acquire(&db_id, &hid, DISK_LEASE_TTL).await {
                Ok(t) => Some(t),
                Err(SubstrateError::LeaseHeld { .. }) => {
                    return Ok(DbDropOutcome::Busy);
                }
                Err(e) => anyhow::bail!("lease acquire for {db_id}: {e}"),
            }
        };
        // The drop is certain now: record it, retiring the database's off-host backup item in
        // the same transaction (P0-CAT-2), BEFORE destroying anything. A crash after this
        // leaves no live item for a database that is gone; a copy taken before it is refused.
        if let Err(e) = plat.store.record_db_dropped(project_id) {
            if let Some(t) = own_token {
                let _ = plat.lease.release(&t).await;
            }
            return Err(e.context(format!("recording the drop of {db_id}")));
        }
        info!(project = %project_id, db_vm = %db_id, "dropping dedicated DB VM + disk (tenant request)");
        let reaped = reap_db_vm_locked(&mut plat, &db_id).await;
        let released = match own_token {
            Some(t) => plat.lease.release(&t).await.map_err(|e| format!("db data disk lease: {e}")),
            None => Ok(()),
        };
        match reaped {
            Ok((alloc, dir, mut errors)) => {
                errors.extend(released.err());
                (alloc, dir, errors)
            }
            Err(mut errors) => {
                errors.extend(released.err());
                anyhow::bail!("dropping {db_id}: {}", errors.join("; "));
            }
        }
    };
    errors.extend(finish_db_vm_teardown(&db_id, alloc, &data_dir).await);
    if !errors.is_empty() {
        // Surface it (500): the tenant retries the drop, which is idempotent.
        anyhow::bail!("dropping {db_id}: {}", errors.join("; "));
    }
    Ok(DbDropOutcome::Dropped)
}

/// Best-effort teardown of a project's **sibling DB VM** (`{project_id}.db`). Mirrors
/// [`handle_teardown`]'s reap keyed by the rendered DB id: stop the VM, hard-kill any surviving
/// Firecracker (BEFORE destroying its disk, so a live FC can't corrupt a reused loop device),
/// destroy the DB data disk + release its lease, drop lifecycle/snapshot state, free the IP/TAP,
/// and remove the on-disk artifacts. Idempotent and safe for a project with no DB VM (every step
/// no-ops). The rendered id's `.` is dot-escaped by [`vm_identity::fc_sock_pkill_pattern`], so the
/// pkill can never match a sibling tenant's Firecracker. `Err` lists every step that failed.
pub(crate) async fn teardown_db_vm_sibling(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
) -> std::result::Result<(), String> {
    let db_id = vm_identity::vm_id(project_id, vm_identity::VmRole::Db);
    let (alloc, data_dir, mut errors) = {
        let Some(mut plat) = lock_when_db_vm_idle(platform, &db_id).await else {
            return Err(format!(
                "a wake/hibernate/boot of {db_id} is still in flight; nothing torn down"
            ));
        };
        reap_db_vm_locked(&mut plat, &db_id)
            .await
            .map_err(|errors| errors.join("; "))?
    };
    errors.extend(finish_db_vm_teardown(&db_id, alloc, &data_dir).await);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Take the platform lock once no wake/hibernate of the DB VM `db_id` and no `boot_db_vm` for it
/// is in flight (those drop the lock during the slow VM op; reaping under one would free a disk
/// or allocation a booting VM is about to use). Waits up to ~30s; `None` if still busy then.
pub(crate) async fn lock_when_db_vm_idle<'a>(
    platform: &'a Arc<Mutex<PlatformState>>,
    db_id: &str,
) -> Option<tokio::sync::MutexGuard<'a, PlatformState>> {
    for _ in 0..=150 {
        let plat = platform.lock().await;
        let in_flight = matches!(
            plat.vm_states.get(db_id),
            Some(VmLifecycle::Waking) | Some(VmLifecycle::Hibernating)
        ) || plat.db_boots.get(db_id).is_some_and(|n| *n > 0);
        if !in_flight {
            return Some(plat);
        }
        plat.sleeps.call_off(db_id);
        drop(plat);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    None
}

/// The locked half of [`teardown_db_vm_sibling`]: stop + hard-kill the DB VM, release its lease,
/// destroy its disk, drop its lifecycle/snapshot/allocation rows. Runs in ONE locked section so no
/// wake can interleave (a wake needs the lock to set `Waking`). Returns what the unlocked
/// [`finish_db_vm_teardown`] needs, plus the steps that failed. `Err` = its Firecracker survived:
/// nothing past the kill was touched, and [`finish_db_vm_teardown`] must not run either.
pub(crate) async fn reap_db_vm_locked(
    plat: &mut PlatformState,
    db_id: &str,
) -> std::result::Result<(Option<VmAllocation>, PathBuf, Vec<String>), Vec<String>> {
    let mut errors = Vec::new();
    if let Some(mut vm) = plat.vms.remove(db_id)
        && let Err(e) = vm.stop().await
    {
        errors.push(format!("db vm stop: {e}"));
    }
    plat.vm_incarnations.retire(db_id);
    // Kill any DB Firecracker not tracked in `vms` BEFORE destroying its disk. One that
    // survives must not have its disk or allocation freed under it: leave both for a retry.
    if let Err(e) = reap_firecracker(db_id).await {
        errors.push(format!("db firecracker: {e}; disk and allocation left for the retry"));
        return Err(errors);
    }
    handoff::remove(&plat.data_dir.join("run"), db_id);
    Ok(free_vm_locked(plat, db_id, errors).await)
}

/// What a DB or mail VM that is proven dead held: its lease, disk, rows and, for a mail VM, slot.
/// The same results as [`reap_db_vm_locked`]'s.
pub(crate) async fn free_vm_locked(
    plat: &mut PlatformState,
    db_id: &str,
    mut errors: Vec<String>,
) -> (Option<VmAllocation>, PathBuf, Vec<String>) {
    release_lease_or_keep(plat, db_id, &mut errors, "data disk lease").await;
    let dd = plat.data_disk.clone();
    if let Err(e) = dd.destroy(db_id).await {
        errors.push(format!("data disk: {e}"));
    }
    plat.vm_states.remove(db_id);
    plat.vm_rootfs_hashes.remove(db_id);
    plat.wake_failures.remove(db_id);
    let mut alloc = match plat.store.get_vm_allocation(db_id) {
        Ok(a) => a,
        Err(e) => {
            errors.push(format!("vm allocation read: {e}"));
            None
        }
    };
    if let Err(e) = plat.store.remove_snapshot_meta(db_id) {
        errors.push(format!("snapshot meta: {e}"));
    }
    match vm_identity::split_vm_id(db_id).1 {
        // Before the row goes too: the VM may take its slot back at once, and mustn't lose its TAP.
        // One that won't go keeps the slot from everybody else, until the release deletes it.
        vm_identity::VmRole::App | vm_identity::VmRole::Db => {
            if let Some(a) = alloc.take()
                && let Err(e) = teardown_tap(&a.tap_device).await
            {
                errors.push(format!("tap: {e}"));
            }
        }
        // P0-MBX-1: under the lock and before the row goes, so that a fence only ever changes with
        // its slot. A fence that won't go keeps the slot.
        vm_identity::VmRole::Mail => {
            if let Some(a) = alloc.take()
                && let Err(e) = teardown_mail_slot(&a.tap_device).await
            {
                errors.push(format!("slot: {e:#}"));
                return (None, plat.data_dir.clone(), errors);
            }
        }
    }
    if let Err(e) = plat.store.remove_vm_allocation(db_id) {
        errors.push(format!("vm allocation: {e}"));
    }
    (alloc, plat.data_dir.clone(), errors)
}

/// The unlocked half of [`teardown_db_vm_sibling`], and of a mail VM's removal: free the TAP + remove on-disk artifacts.
/// Returns the steps that failed.
pub(crate) async fn finish_db_vm_teardown(
    db_id: &str,
    alloc: Option<VmAllocation>,
    data_dir: &Path,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(a) = alloc
        && let Err(e) = teardown_tap(&a.tap_device).await
    {
        errors.push(format!("tap: {e}"));
    }
    // `remove_project_artifacts` for a `.db` id clears content-images/`{id}.db.ext4`,
    // data-disks/`{id}.db.{img,holder}`, snapshots/`{id}.db`, run/`{id}.db`; the base-only trees
    // (hosting/builds/git/buildcache/`{id}.db`) simply don't exist → no-ops.
    if let Err(e) = remove_project_artifacts(data_dir, db_id).await {
        errors.push(format!("artifacts: {e}"));
    }
    errors
}

/// Remove every per-project on-disk artifact (content image, data disk, snapshot,
/// run dir, hosting tree, build workspace + caches, git repo). Every path is attempted;
/// absent ones count as removed. `Err` lists each removal that failed — the caller must not
/// treat the id as reaped, since a survivor would be inherited by the next owner of the slug.
pub(crate) async fn remove_project_artifacts(
    data_dir: &Path,
    project_id: &str,
) -> std::result::Result<(), String> {
    let mut errors = Vec::new();
    let role = vm_identity::split_vm_id(project_id).1;
    let mut files = vec![vm_paths::metadata_image(data_dir, project_id)];
    // Data disk: legacy `.ext4` plus the loop-managed `.img` + its holder record.
    let disks = vm_paths::data_disks(data_dir, role);
    for f in [
        format!("{project_id}.ext4"),
        format!("{project_id}.img"),
        format!("{project_id}.holder"),
    ] {
        files.push(disks.join(f));
    }
    for path in files {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    // `buildcache/{id}/` holds the per-(project,language) warm-cache images: purged so a
    // recreated same-name project can't inherit the prior tenant's cache (the project id IS
    // the slug). `git/{id}.git` is the push-to-deploy bare repo. `diagnostics/{id}/` holds the
    // agent watchdog's reports, which quote the tenant's console output.
    let mut dirs: Vec<PathBuf> = ["hosting", "builds", "buildcache", "diagnostics"]
        .iter()
        .map(|d| data_dir.join(d).join(project_id))
        .collect();
    dirs.push(vm_paths::snapshots(data_dir, project_id));
    dirs.push(vm_paths::run(data_dir, project_id).join(project_id));
    dirs.push(data_dir.join("git").join(format!("{project_id}.git")));
    for path in dirs {
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Centralized force-stop + state reconciliation for a project whose graceful
/// hibernate could not complete (wedged agent, pause/snapshot timeout, or error).
/// Idempotent and best-effort: every step is independently fallible-ignored so a
/// failure in one does not strand the others. After this runs the project is left
/// as Hibernated-with-no-snapshot, so the next request cold-boots cleanly.
///
/// `incarnation`: `Some(n)` when acting for a specific VM (a hibernate that dropped the lock) —
/// if `n` is no longer current, a newer incarnation (or a teardown) owns the id and this only
/// settles our own leftover `Hibernating` ([`settle_superseded_hibernate`]): the pkill/TAP-teardown/
/// token-release below are id-keyed and would hit the NEWER VM. The caller has already stopped its
/// own FC. `None` = unconditional (the shutdown last resort).
pub(crate) async fn force_stop_and_cleanup(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
    incarnation: Option<u64>,
) {
    match vm_identity::split_vm_id(project_id).1 {
        vm_identity::VmRole::App | vm_identity::VmRole::Db => {}
        vm_identity::VmRole::Mail => {
            return crate::mail_vm::force_stop(platform, project_id, incarnation).await;
        }
    }
    let mut plat = platform.lock().await;
    if let Some(n) = incarnation
        && !plat.vm_incarnations.is_current(project_id, n)
    {
        tracing::warn!(project = %project_id,
            "VM superseded mid-hibernate; skipping force-stop cleanup of the newer incarnation");
        settle_superseded_hibernate(&mut plat, project_id);
        return;
    }
    force_stop_locked(&mut plat, project_id).await;
}

/// [`force_stop_and_cleanup`] of whatever VM the id has, for a caller that holds the platform lock
/// and goes on under it.
pub(crate) async fn force_stop_locked(plat: &mut PlatformState, project_id: &str) {
    // The VM handle may already be gone (hibernate_project removes it before the
    // pause that fails) — stop() it if present, but don't rely on it.
    if let Some(mut vm) = plat.vms.remove(project_id) {
        let _ = vm.stop().await;
    }
    plat.vm_incarnations.retire(project_id);
    plat.vm_rootfs_hashes.remove(project_id);
    // The FC is being reaped below — drop its re-adoption record so a later start can't adopt it.
    // (hibernate_project already removed it before its pause; idempotent if so.)
    handoff::remove(&plat.data_dir.join("run"), project_id);

    // Everything id-keyed — the FC kill, the disk release, the TAP teardown — runs UNDER the lock
    // and BEFORE `Hibernated` is published below: deploy / boot_db_vm / wake treat `Hibernated` as
    // settled and proceed, so a kill or TAP teardown still pending after it could land on the NEXT
    // incarnation's FC/TAP (same socket path, same TAP name). Kill first, then release the disk.
    //
    // Guarantee the leaked Firecracker process dies even when `vms` had no handle.
    let _ = tokio::process::Command::new("pkill")
        // Anchor to the EXACT api-sock path segment (/<id>/firecracker.sock), not an unanchored
        // `firecracker.*<id>` substring of the whole cmdline: project ids are user-chosen slugs
        // ([a-z0-9-]), and every FC cmdline carries `--api-sock .../run/<id>/firecracker.sock`, so
        // a short id like `a` matched as a substring would SIGKILL every tenant's FC host-wide
        // (cross-tenant kill). `<id>` is a single path segment bounded by `/`, so `/a/` never
        // matches `/ab/`. A rendered DB VM id (`{id}.db`) carries a `.` — itself an ERE
        // metacharacter — so `fc_sock_pkill_pattern` escapes every `.` in the id (else `foo.db`
        // would match `/fooadb/…` and cross-tenant-kill project `fooadb`).
        .args(["-f", &vm_identity::fc_sock_pkill_pattern(project_id)])
        .status()
        .await;

    // Release the data-disk hold so the next wake re-fences.
    if let Some(token) = plat.disk_tokens.remove(project_id) {
        let dd = plat.data_disk.clone();
        let ls = plat.lease.clone();
        release_data_disk(&dd, &ls, project_id, token).await;
    }

    // Tear down TAP so cleanup_orphans reconciles consistently on next boot (a
    // leaked-but-listening process would otherwise read as "reachable" and the
    // stale allocation would never be reaped). wake re-runs setup_tap.
    if let Ok(Some(a)) = plat.store.get_vm_allocation(project_id) {
        let _ = teardown_tap(&a.tap_device).await;
    }

    // Drop any snapshot meta so wake deterministically cold-boots rather than
    // trying to restore a stale or half-written snapshot.
    let _ = plat.store.remove_snapshot_meta(project_id);

    // Persisted state -> Hibernated keeps the project's domains routed so the next
    // request cold-boots cleanly (snapshot is gone, so wake falls through to boot).
    if let Ok(Some(mut proj)) = plat.store.get_project(project_id) {
        proj.state = ProjectState::Hibernated;
        let _ = plat.store.update_project(&proj);
    }

    // Never leave it stuck at Hibernating (shared with the idle loop — that would
    // make wake_project spin and bail on every subsequent request).
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernated);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::{Store, VmAllocation};

    /// A deleted project leaves no VM behind, whatever its role: a leftover allocation or disk
    /// would be the next owner's of the id. A project whose id only looks like its VM's is not
    /// touched.
    #[tokio::test]
    async fn teardown_takes_every_vm_of_the_project_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store.clone());
        let ours = vm_identity::VmRole::ALL.iter();
        let ours: Vec<_> = ours.map(|r| vm_identity::vm_id("tdshop", *r)).collect();
        let other = "tdshop-db".to_string();
        let image = |id: &str| vm_paths::metadata_image(dir.path(), id);
        let disk = |id: &str| {
            let disks = vm_paths::data_disks(dir.path(), vm_identity::split_vm_id(id).1);
            disks.join(format!("{id}.img"))
        };
        for (n, id) in ours.iter().chain([&other]).enumerate() {
            let alloc = VmAllocation {
                project_id: id.clone(),
                ip: format!("172.16.0.{}", 200 + n),
                tap_device: format!("jkbtd{n}"), // no such device
                mac: String::new(),
                host_id: String::new(),
                placement_epoch: 0,
                held_since: None,
            };
            // Only root can free a mail VM's slot: `a_mail_vms_slot_goes_with_its_fence_or_stays`.
            match vm_identity::split_vm_id(id).1 {
                vm_identity::VmRole::App | vm_identity::VmRole::Db => {
                    store.save_vm_allocation(&alloc).unwrap()
                }
                vm_identity::VmRole::Mail => {}
            }
            for f in [image(id), disk(id)] {
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(f, b"x").unwrap();
            }
            plat.vm_states.insert(id.clone(), VmLifecycle::Hibernated);
        }
        // The mail disk goes only as a deleted plane's.
        let mail = jkbase_control::store::test_support::mail_sender;
        mail(&store, "tdshop", "t1", "shop.example", false, 1);
        store.enable_mailboxes("tdshop", "t1", 640, 1).unwrap();
        let plane = store.mailbox_plane("tdshop").unwrap().unwrap();
        store.record_mail_vm(&plane).unwrap();
        std::fs::write(disk("tdshop.mail").with_extension("mbx"), &plane.mbx_id).unwrap();
        store.delete_mailbox_plane("tdshop", 2).unwrap();
        let platform = Arc::new(Mutex::new(plat));

        handle_teardown("tdshop", &platform).await.unwrap();

        let plat = platform.lock().await;
        for (id, left) in ours.iter().map(|id| (id, false)).chain([(&other, true)]) {
            let alloc = store.get_vm_allocation(id).unwrap();
            assert_eq!(alloc.is_some(), left, "{id}: allocation");
            assert_eq!(image(id).exists(), left, "{id}: metadata image");
            assert_eq!(disk(id).exists(), left, "{id}: data disk");
            assert_eq!(plat.vm_states.contains_key(id), left, "{id}: state");
        }
    }

    /// A slot whose fence can't be shown gone stays taken: its next VM would inherit it. Here the
    /// TAP is no slot's, so it can't be shown, root or not.
    #[tokio::test]
    async fn a_mail_vms_slot_goes_with_its_fence_or_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store.clone());
        let id = "tdslot.mail";
        let alloc = VmAllocation {
            project_id: id.into(),
            ip: "172.16.0.200".into(),
            tap_device: "jkbtdx".into(),
            mac: String::new(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        };
        store.save_vm_allocation(&alloc).unwrap();
        let (alloc, _, errors) = free_vm_locked(&mut plat, id, Vec::new()).await;
        assert!(alloc.is_none(), "nothing for the unlocked half to free");
        assert!(errors.iter().any(|e| e.starts_with("slot: ")), "{errors:?}");
        assert!(store.get_vm_allocation(id).unwrap().is_some());
    }

    /// Its VM may take the slot back as soon as the lock is let go, so nothing is left to delete then.
    #[tokio::test]
    async fn a_db_vms_tap_isnt_left_for_after_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store.clone());
        let id = "tdtap.db";
        plat.allocate_vm(id).unwrap();
        let (left, _, errors) = free_vm_locked(&mut plat, id, Vec::new()).await;
        assert!(left.is_none() && errors.is_empty(), "{errors:?}");
        assert!(store.get_vm_allocation(id).unwrap().is_none());
    }

    /// Absent artifacts count as removed (teardown is retried, so it must be idempotent), but a
    /// removal that fails must be REPORTED: the control plane keeps the id tombstoned until a
    /// retry removes it, so the next owner of the slug can never reopen e.g. `{id}.img`.
    #[tokio::test]
    async fn remove_project_artifacts_is_idempotent_and_reports_failures() {
        let dd = std::env::temp_dir().join(format!("jkb-artifacts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dd);
        let disks = dd.join("data-disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(dd.join("hosting").join("app").join("live")).unwrap();
        std::fs::write(disks.join("app.holder"), b"x").unwrap();
        // Something `remove_file` can't remove where the data disk image should be.
        std::fs::create_dir_all(disks.join("app.img").join("x")).unwrap();

        let err = remove_project_artifacts(&dd, "app").await.unwrap_err();
        assert!(err.contains("app.img"), "{err}");
        // Every other path was still attempted.
        assert!(!disks.join("app.holder").exists());
        assert!(!dd.join("hosting").join("app").exists());

        std::fs::remove_dir_all(disks.join("app.img")).unwrap();
        remove_project_artifacts(&dd, "app").await.unwrap();
        remove_project_artifacts(&dd, "never-existed").await.unwrap();
        let _ = std::fs::remove_dir_all(&dd);
    }
}
