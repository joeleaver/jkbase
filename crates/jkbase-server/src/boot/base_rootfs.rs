//! The content-addressed base rootfs: build, pin at `base-rootfs/<hash>.ext4`, and GC.

use crate::cli::Args;
use crate::{handoff, rootfs_cas};
use anyhow::Result;
use jkbase_common::vm_paths;
use jkbase_control::store::{SnapshotMeta, Store};
use jkbase_orch::rootfs;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Content-address the base rootfs so a redeploy that ships a new agent can never poison a
/// pre-existing hibernation snapshot (incident: nlnwt, 2026-06-26). The staging artifact at
/// `base-rootfs.ext4` is built by the deploy script in prod (apko may not be on the service's PATH)
/// or the local-dev fallback; we hash it and pin it immutably at `base-rootfs/<hash>.ext4`. ORDER
/// IS LOAD-BEARING (see docs/rootfs-cas-snapshot-durability.md): CAS-ize → GC, ALL synchronously
/// here, before any loop that can boot/restore a VM is spawned (the HA reconciler/disk-fence,
/// spawned after this returns) and before the proxy binds. VM re-adoption (§6) changes the premise
/// that this used to depend on: runtime FCs now SURVIVE a restart (they live in the jkbase-runtime
/// cgroup), so we do NOT reap them here — the old blunt pre-GC reaper is gone. Instead the
/// survivors' rootfs blobs are kept out of the sweep (the keep-set scan below), and the full
/// verify/adopt/reap of survivors happens after PlatformState is built (§6b). GC unlinking a
/// still-mapped blob is non-destructive anyway (the FC holds the fd; bytes survive until it
/// closes), and a true orphan is reaped in §6b.
pub(crate) async fn place_and_gc(
    args: &Args,
    data_dir: &Path,
    store: &Store,
) -> Result<(PathBuf, String)> {
    let staging_rootfs = data_dir.join("base-rootfs.ext4");
    rootfs::build_base_rootfs(&args.agent_bin, &staging_rootfs).await?;
    let cas_dir = data_dir.join("base-rootfs");
    let (base_rootfs_path, base_rootfs_hash) = rootfs_cas::place(&staging_rootfs, &cas_dir)?;
    // FAIL CLOSED: only reap a blob we can PROVE no restorable snapshot references. If we can't
    // enumerate every snapshot's stamped hash, skip all deletes (a partial set would reap a live
    // blob). Over-deletion is self-healing anyway (missing blob ⇒ non-viable restore ⇒ cold boot).
    match store.list_snapshot_metas() {
        Ok(metas) => {
            // §6a: keep every LIVE survivor's mapped rootfs blob — an upgrade mints a new
            // current_hash, and a survivor that hibernated before this start carries no snapshot
            // yet, so without this union its (old) blob would be reaped and its next hibernate
            // would stamp a missing blob → forced cold-boot. Cheap scan of run/*/handoff.json.
            let runs = vm_paths::roots(data_dir).into_iter().map(|r| r.join("run"));
            let running: Vec<_> = runs.flat_map(|d| handoff::scan(&d)).collect();
            let running = running.iter().map(|rec| rec.base_rootfs_hash.as_str());
            let keep = still_needed(&base_rootfs_hash, &metas, running);
            match rootfs_cas::gc(&cas_dir, &keep) {
                Ok(removed) if !removed.is_empty() => {
                    info!(
                        count = removed.len(),
                        "GC: reaped unreferenced base-rootfs blobs"
                    )
                }
                Ok(_) => {}
                Err(e) => warn!(error = %e, "base-rootfs GC failed; skipped (no blobs reaped)"),
            }
        }
        Err(e) => {
            warn!(error = %e, "could not enumerate snapshots; skipping base-rootfs GC (fail closed)")
        }
    }
    Ok((base_rootfs_path, base_rootfs_hash))
}

/// The blobs no GC may take: the one that boots next, those `running` VMs have mapped, and those a
/// snapshot was taken over, in either field of its record.
fn still_needed<'a>(
    current: &'a str,
    metas: &'a [SnapshotMeta],
    running: impl Iterator<Item = &'a str>,
) -> HashSet<String> {
    let stamped = metas.iter().flat_map(SnapshotMeta::rootfs_hashes);
    let needed = stamped
        .chain(running)
        .filter(|h| rootfs_cas::is_sha256_hex(h));
    needed.chain([current]).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshots_rootfs_is_kept_whichever_field_names_it() {
        let hash = |c: char| c.to_string().repeat(64);
        let meta = |base: Option<String>, v2: Option<String>| SnapshotMeta {
            project_id: "p".into(),
            snapshot_path: "/s".into(),
            mem_file_path: "/m".into(),
            created_at: 0,
            vcpu_count: 1,
            mem_size_mib: 1024,
            base_rootfs_hash: base,
            rootfs_hash_v2: v2,
            deployment_version: None,
            unconfirmed: false,
        };
        let metas = [
            meta(Some(hash('a')), None),
            meta(None, Some(hash('b'))),
            meta(None, None),
            meta(Some("../x".into()), Some("y".into())),
        ];
        let (current, running) = (hash('c'), hash('d'));
        let keep = still_needed(&current, &metas, [running.as_str(), ""].into_iter());
        assert_eq!(keep, ['a', 'b', 'c', 'd'].map(hash).into());
    }
}
