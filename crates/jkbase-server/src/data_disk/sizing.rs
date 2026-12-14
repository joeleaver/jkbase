//! Sizing a data disk: the tenant's `[database].size`, floored at the platform default and
//! capped project-wide at the storage quota, with the per-target build caches yielding to it.

use super::DATA_DISK_MIB;
use crate::platform::PlatformState;
use crate::project_facts::check_project_has_volumes;
use crate::vm_identity;
use jkbase_control::api::LayerCaches;
use std::path::Path;
use std::sync::Arc;
use tracing::info;

/// What bounds a project's data disks: its storage quota, and the per-target build caches that
/// give way to them.
pub(crate) struct DiskBudget {
    pub(crate) cap_bytes: u64,
    pub(crate) caches: Option<Arc<dyn LayerCaches>>,
}

impl DiskBudget {
    pub(crate) fn of(plat: &PlatformState, project_id: &str) -> Self {
        Self {
            cap_bytes: disk_cap_bytes(&plat.store, project_id),
            caches: plat.layer_caches.clone(),
        }
    }
}

/// A disk's size, as [`disk_size_for`] decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskSize {
    mib: u64,
    /// The quota's budget kept the disk below its wanted size.
    short: bool,
}

impl DiskSize {
    fn whole(mib: u64) -> Self {
        Self { mib, short: false }
    }
}

/// Desired size (MiB) of data disk `disk_id` (a rendered vm id: `{id}` for the app VM, `{id}.db`
/// for a dedicated DB VM): the managed-DB `[database].size` (parsed host-side at deploy into the
/// BASE project's `_database.json` `size_mib`) when present, else the platform default
/// [`DATA_DISK_MIB`]. Read at deploy AND every wake so a re-sized DB grows on the next boot
/// (`ensure` never shrinks). Floored at the default — a disk is never smaller than the platform
/// minimum, so a too-small `size` is harmless. A non-DB project gets the default unchanged.
///
/// Capped PROJECT-WIDE at the storage quota (`cap_bytes`): `size` is tenant input and a disk is
/// real host capacity the guest can fill between checks, while the quota is otherwise only checked
/// at deploy / object-write time. The DB-holding disk gets the quota MINUS everything else the
/// project reserves ([`jkbase_common::storage::project_reserved_bytes`]: its other disks at their
/// full size — what their guests can fill, not what they've filled — plus content, the live
/// deployment, build caches and the object store), so the next quota check still fits and a
/// dedicated project can't spend its budget once per disk. An app disk a dedicated project will
/// create for its volumes but hasn't yet is reserved at its fixed default, so boot order can't
/// decide the total. A larger `size` is clamped, not refused, so the project still boots.
/// Residuals: the per-disk floor wins over the budget, and a dedicated project that adds volumes
/// AFTER its DB disk took the budget gets a default app disk on top (each ≤ one [`DATA_DISK_MIB`]);
/// a disk grown before its quota was lowered keeps its size (`ensure` never shrinks). The deploy
/// cap then refuses any deploy that grows such a project further.
///
/// The budget walk (object store included) runs only when the disk would actually GROW — never
/// on the steady-state wake, whose latency it would otherwise tax. Blocking fs: callers go through
/// [`data_disk_mib`], which also sheds the project's per-target build caches when the budget cuts
/// the disk short ([`DiskSize::short`]).
///
/// `holds_db`: whether this disk holds the managed DB (the DB VM's, or a co-located app VM's).
/// A dedicated project's app-VM disk only carries its own volumes, so it stays at the default.
fn disk_size_for(data_dir: &Path, disk_id: &str, holds_db: bool, cap_bytes: u64) -> DiskSize {
    if !holds_db {
        return DiskSize::whole(DATA_DISK_MIB);
    }
    const MIB: u64 = 1024 * 1024;
    let (base, role) = vm_identity::split_vm_id(disk_id);
    let path = data_dir
        .join("hosting")
        .join(base)
        .join("live")
        .join("_database.json");
    let configured = std::fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v.get("size_mib").and_then(serde_json::Value::as_u64));
    let wanted = configured.unwrap_or(0).max(DATA_DISK_MIB);
    // This disk's slot among `data_disk_images` (the app slot — `{base}.img` or legacy `.ext4` —
    // or `{base}.db.img`), and its current logical size.
    let db_img = data_dir.join("data-disks").join(format!("{base}.db.img"));
    let is_db_disk = role == vm_identity::VmRole::Db;
    let disks = jkbase_common::storage::data_disk_images(data_dir, base);
    let own_bytes = disks
        .iter()
        .filter(|p| (**p == db_img) == is_db_disk)
        .filter_map(|p| std::fs::metadata(p).ok())
        .fold(0u64, |acc, md| acc.saturating_add(md.len()));
    if wanted.saturating_mul(MIB) <= own_bytes {
        return DiskSize::whole(wanted); // no growth: `ensure` is a no-op, skip the budget walk
    }
    let mut other_bytes =
        jkbase_common::storage::project_reserved_bytes(data_dir, base).saturating_sub(own_bytes);
    let app_disk_exists = disks.iter().any(|p| *p != db_img);
    if is_db_disk && !app_disk_exists && check_project_has_volumes(data_dir, base) {
        other_bytes = other_bytes.saturating_add(DATA_DISK_MIB * MIB);
    }
    let budget_mib = cap_bytes.saturating_sub(other_bytes) / MIB;
    DiskSize {
        mib: wanted.min(budget_mib).max(DATA_DISK_MIB),
        short: budget_mib < wanted,
    }
}

/// [`disk_size_for`], shedding the project's per-target build caches first when the quota cuts
/// the disk's growth short and they hold any of it (design §2.3: rebuildable, so they yield to
/// real data), then sizing again. Runs only on the growth path: a disk already at its wanted size
/// comes back unshortened, so a steady-state wake never walks or sheds. Unlike an object write
/// (which either fits or not), any shed helps here: the disk grows by what the caches freed, even
/// when the quota still keeps it short of `[database].size`.
///
/// Sheds with [`LayerCaches::drop_idle`], never waiting on a cache a build holds: a wake is awaited
/// inline by the proxy, and a build holds its cache lock for minutes. So no lock this path holds
/// (the deploy lock, a boot's allocation) can ever be part of a wait cycle with a build's.
pub(crate) async fn data_disk_mib(
    data_dir: &Path,
    disk_id: &str,
    holds_db: bool,
    budget: &DiskBudget,
) -> u64 {
    let size = size_off_runtime(data_dir, disk_id, holds_db, budget.cap_bytes).await;
    let Some(caches) = budget.caches.as_ref().filter(|_| size.short) else {
        return size.mib;
    };
    let (base, _) = vm_identity::split_vm_id(disk_id);
    let held = caches.footprint_bytes(base);
    if held == 0 {
        return size.mib;
    }
    let dropped = caches.drop_idle(base).await;
    info!(project = %base, disk = %disk_id, dropped, held, mib = size.mib,
          "data disk cut short by the storage quota: per-target build caches shed");
    if dropped == 0 {
        return size.mib;
    }
    size_off_runtime(data_dir, disk_id, holds_db, budget.cap_bytes)
        .await
        .mib
}

/// [`disk_size_for`] off the async runtime (its budget walk can cover a large object store). A
/// failed task falls back to the platform floor — safe, as `ensure` never shrinks a disk.
async fn size_off_runtime(data_dir: &Path, disk_id: &str, holds_db: bool, cap: u64) -> DiskSize {
    let (dd, id) = (data_dir.to_path_buf(), disk_id.to_string());
    tokio::task::spawn_blocking(move || disk_size_for(&dd, &id, holds_db, cap))
        .await
        .unwrap_or(DiskSize::whole(DATA_DISK_MIB))
}

/// The project's storage quota in bytes, the ceiling for its data disk
/// ([`disk_size_for`]). A store error falls back to the platform default quota.
pub(crate) fn disk_cap_bytes(store: &jkbase_control::store::Store, project_id: &str) -> u64 {
    store
        .get_quota(project_id)
        .map(|q| q.storage_bytes_max)
        .unwrap_or(jkbase_control::store::DEFAULT_QUOTA.storage_bytes_max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_disk_mib_for(data_dir: &Path, disk_id: &str, holds_db: bool, cap: u64) -> u64 {
        disk_size_for(data_dir, disk_id, holds_db, cap).mib
    }

    /// The live tree's own manifests (`_database.json`, …) count against the project budget, so
    /// a budget that would land exactly on a GiB boundary rounds down one MiB.
    const LIVE_MIB: u64 = 1;

    #[test]
    fn data_disk_size_is_floored_at_default_and_capped_at_quota() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jkbase-disksize-{nanos}"));
        let live = root.join("hosting").join("p").join("live");
        std::fs::create_dir_all(&live).unwrap();
        let gib = 1024 * 1024 * 1024u64;
        let set = |mib: u64| {
            std::fs::write(
                live.join("_database.json"),
                format!(r#"{{"size_mib": {mib}}}"#),
            )
            .unwrap()
        };
        // No `_database.json` → the default.
        assert_eq!(data_disk_mib_for(&root, "p", true, 16 * gib), DATA_DISK_MIB);
        set(8192);
        assert_eq!(data_disk_mib_for(&root, "p", true, 16 * gib), 8192);
        // Too small → floored at the default.
        set(10);
        assert_eq!(data_disk_mib_for(&root, "p", true, 16 * gib), DATA_DISK_MIB);
        // Tenant-declared size beyond the storage quota → clamped to the quota.
        set(1024 * 1024 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p", true, 16 * gib),
            16 * 1024 - LIVE_MIB
        );
        // A quota below the default never shrinks a disk below the platform floor.
        assert_eq!(data_disk_mib_for(&root, "p", true, 1), DATA_DISK_MIB);
        // A dedicated project's app-VM disk doesn't hold the DB → default, whatever `size` says.
        set(8192);
        assert_eq!(
            data_disk_mib_for(&root, "p", false, 16 * gib),
            DATA_DISK_MIB
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The quota caps a project's disks TOGETHER, not each: a dedicated project's DB disk gets
    /// only what its other disks (by logical size — what their guests can fill) leave over.
    #[test]
    fn data_disk_size_is_capped_project_wide_across_app_and_db_disks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jkbase-diskbudget-{nanos}"));
        let live = root.join("hosting").join("p").join("live");
        let disks = root.join("data-disks");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&disks).unwrap();
        let (mib, gib) = (1024 * 1024u64, 1024 * 1024 * 1024u64);
        // Sparse images: logical size only, nothing allocated.
        let disk = |name: &str, mib_len: u64| {
            std::fs::File::create(disks.join(name))
                .unwrap()
                .set_len(mib_len * mib)
                .unwrap();
        };
        std::fs::write(live.join("_database.json"), r#"{"size_mib": 1048576}"#).unwrap();

        // No other disk yet → the DB disk may take the whole quota.
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            16 * 1024 - LIVE_MIB
        );
        // A dedicated project that declares volumes will get a default app disk: reserved up
        // front, so the DB VM booting first can't spend it.
        std::fs::create_dir_all(live.join("_servers")).unwrap();
        std::fs::write(
            live.join("_servers").join("api.json"),
            r#"{"volumes": [{"name": "data", "mount": "/data"}]}"#,
        )
        .unwrap();
        assert!(check_project_has_volumes(&root, "p"));
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            16 * 1024 - DATA_DISK_MIB - LIVE_MIB
        );
        std::fs::remove_dir_all(live.join("_servers")).unwrap();

        // An existing app disk (here grown to 3 GiB, e.g. a former co-located DB) is subtracted
        // at its LOGICAL size, though sparse — its guest can still fill it.
        disk("p.img", 3 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            13 * 1024 - LIVE_MIB
        );
        // The legacy `.ext4` app slot counts the same way when there's no `.img`.
        std::fs::remove_file(disks.join("p.img")).unwrap();
        disk("p.ext4", 3 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            13 * 1024 - LIVE_MIB
        );
        // The DB disk's OWN current size never counts against itself (re-sizing on wake).
        disk("p.db.img", 13 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            13 * 1024 - LIVE_MIB
        );
        // …and it counts against a co-located app disk (a stale sibling after a tier change).
        assert_eq!(
            data_disk_mib_for(&root, "p", true, 16 * gib),
            3 * 1024 - LIVE_MIB
        );
        // Other projects' disks are never part of this budget.
        disk("q.db.img", 8 * 1024);
        disk("p2.img", 8 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            13 * 1024 - LIVE_MIB
        );
        // A budget exhausted by other disks still floors at the platform minimum.
        disk("p.ext4", 16 * 1024);
        assert_eq!(
            data_disk_mib_for(&root, "p.db", true, 16 * gib),
            DATA_DISK_MIB
        );
        // A dedicated project's app disk doesn't hold the DB → the default, budget irrelevant.
        assert_eq!(
            data_disk_mib_for(&root, "p", false, 16 * gib),
            DATA_DISK_MIB
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Everything ELSE the project reserves comes out of the disk budget too (so the next deploy /
    /// object write still fits), but only when the disk would grow — a disk already at its wanted
    /// size is left alone however full the rest of the quota is.
    #[test]
    fn data_disk_budget_subtracts_non_disk_usage_only_when_growing() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jkbase-diskbudget2-{nanos}"));
        let live = root.join("hosting").join("p").join("live");
        std::fs::create_dir_all(&live).unwrap();
        let (mib, gib) = (1024 * 1024u64, 1024 * 1024 * 1024u64);
        std::fs::write(live.join("_database.json"), r#"{"size_mib": 4096}"#).unwrap();
        // 3 GiB of objects (sparse, so the test stays cheap; `dir_bytes` counts logical length).
        let bkt = root.join("objectstore").join("p").join("b");
        std::fs::create_dir_all(&bkt).unwrap();
        std::fs::File::create(bkt.join("o"))
            .unwrap()
            .set_len(3 * gib)
            .unwrap();
        // Creating the DB disk under a 5 GiB quota: 5 − 3 (objects) − the manifest → just under 2 GiB,
        // not the 4 GiB `size`.
        let got = data_disk_mib_for(&root, "p.db", true, 5 * gib);
        assert!((DATA_DISK_MIB..2048).contains(&got), "got {got}");
        // Already at its wanted size → returned as-is, no budget applied (no shrink, no walk).
        let disks = root.join("data-disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::File::create(disks.join("p.db.img"))
            .unwrap()
            .set_len(4096 * mib)
            .unwrap();
        assert_eq!(data_disk_mib_for(&root, "p.db", true, 5 * gib), 4096);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A DB disk the quota cuts short because of the project's per-target build caches sheds
    /// them first and grows as asked; one the budget doesn't cut leaves them be (no walk-and-shed
    /// on a steady-state wake).
    #[tokio::test]
    async fn per_target_caches_yield_to_a_growing_data_disk() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let live = root.join("hosting").join("p").join("live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("_database.json"), r#"{"size_mib": 2048}"#).unwrap();
        let caches_dir = root.join("buildcache").join("p");
        std::fs::create_dir_all(&caches_dir).unwrap();
        let cache = caches_dir.join("cc-api-1.img");
        let warm = caches_dir.join("node.img");
        let mib = 1024 * 1024;
        std::fs::write(&cache, vec![7u8; 8 * mib as usize]).unwrap();
        std::fs::write(&warm, vec![7u8; 4096]).unwrap();
        let caches: Arc<dyn LayerCaches> = Arc::new(
            crate::build_orchestrator::ProjectLayerCaches::new(root.to_path_buf(), Arc::default()),
        );
        let budget = |cap_mib: u64, caches: Option<Arc<dyn LayerCaches>>| DiskBudget {
            cap_bytes: cap_mib * mib,
            caches,
        };

        // Room for the whole 2 GiB beside the cache: nothing to shed.
        let roomy = budget(4096, Some(caches.clone()));
        assert_eq!(data_disk_mib(root, "p.db", true, &roomy).await, 2048);
        assert!(cache.exists());
        // 2 MiB of headroom, 8 MiB of cache: without the caches wired the disk falls short…
        assert_eq!(
            data_disk_mib(root, "p.db", true, &budget(2050, None)).await,
            2050 - 8 - LIVE_MIB
        );
        assert!(cache.exists());
        // …with them, they go and it grows as asked. The language warm cache isn't per-target.
        let tight = budget(2050, Some(caches.clone()));
        assert_eq!(data_disk_mib(root, "p.db", true, &tight).await, 2048);
        assert!(!cache.exists());
        assert!(warm.exists());
    }
}
