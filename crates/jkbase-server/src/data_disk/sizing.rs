//! Sizing a data disk: the tenant's `[volumes].size` and `[database].size`, floored at the platform
//! default and capped project-wide at the storage quota, with the per-target build caches yielding to
//! it.

use crate::platform::PlatformState;
use crate::project_facts::deployment_has_volumes;
use crate::vm_identity::{self, VmRole};
use jkbase_common::storage::{DATA_DISK_MIB, DiskAsk, disk_len, project_reserved_bytes};
use jkbase_control::api::LayerCaches;
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

const MIB: u64 = 1024 * 1024;

/// What bounds a project's data disks: its storage quota, and the per-target build caches that
/// give way to them.
pub(crate) struct DiskBudget {
    pub(crate) cap_bytes: u64,
    pub(crate) caches: Option<Arc<dyn LayerCaches>>,
    /// A disk with a `[volumes].size` grows to it or not at all ([`disk_size_for`]).
    pub(crate) whole_or_keep: bool,
}

impl DiskBudget {
    /// For a deploy, which was checked to have room for what it asks, or a rollback.
    pub(crate) fn of(plat: &PlatformState, project_id: &str) -> Self {
        Self {
            cap_bytes: plat.store.storage_cap_bytes(project_id),
            caches: plat.layer_caches.clone(),
            whole_or_keep: false,
        }
    }

    /// For a wake, which nothing was checked for.
    pub(crate) fn of_wake(plat: &PlatformState, project_id: &str) -> Self {
        Self {
            whole_or_keep: true,
            ..Self::of(plat, project_id)
        }
    }
}

/// A disk's size, as [`disk_size_for`] decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskSize {
    mib: u64,
    /// What the quota's budget lacks for the wanted size; 0 = the disk gets it.
    short_mib: u64,
    /// Being short, the disk keeps its size: only the whole of `short_mib` would help it.
    kept: bool,
}

impl DiskSize {
    fn whole(mib: u64) -> Self {
        Self {
            mib,
            short_mib: 0,
            kept: false,
        }
    }
}

/// Desired size (MiB) of data disk `disk_id` (a rendered vm id: `{id}` for the app VM, `{id}.db`
/// for a dedicated DB VM): what the BASE project's live tree asks of it ([`DiskAsk`]), never below
/// the platform default [`DATA_DISK_MIB`], so a too-small `size` is harmless. Read at deploy AND
/// every wake so a re-sized disk grows on the next boot (`ensure` never shrinks).
///
/// Capped PROJECT-WIDE at the storage quota (`cap_bytes`): `size` is tenant input and a disk is
/// real host capacity the guest can fill between checks, while the quota is otherwise only checked
/// at deploy / object-write time. A disk gets the quota MINUS everything else the project reserves
/// ([`project_reserved_bytes`]: its other disks at their full size — what their guests can fill, not
/// what they've filled — plus content, the live deployment, build caches and the object store), and
/// minus what its sibling disk was asked to grow to and hasn't yet ([`sibling_to_come`]), so the next
/// quota check still fits, a dedicated project can't spend its budget once per disk, and boot order
/// can't decide the total.
///
/// Past the budget nothing fails, so the project still boots:
/// - `[database].size` alone is clamped to it.
/// - With `[volumes].size` the deploy was refused unless all of it fit
///   ([`jkbase_common::storage::DiskGrowth`]). Its own boot may still find less room (an upload
///   finished since, or many secrets went into the metadata image) and takes what there is, as does
///   a rollback's, which nothing refuses. A wake
///   (`whole_or_keep`) grows the disk to the whole size or keeps the one it has: creeping after a
///   budget that changes daily would void the snapshot at every wake.
///
/// Residuals: the per-disk floor wins over the budget, and a dedicated project that adds volumes
/// without a size AFTER its DB disk took the budget gets a default app disk on top (each ≤ one
/// [`DATA_DISK_MIB`]); a disk grown before its quota was lowered keeps its size (`ensure` never
/// shrinks). The deploy cap then refuses any deploy that grows such a project further.
///
/// The budget walk (object store included) runs only when the disk would actually GROW — never
/// on the steady-state wake, whose latency it would otherwise tax. Blocking fs: callers go through
/// [`data_disk_mib`], which also sheds the project's per-target build caches when the budget cuts
/// the disk short.
///
/// `holds_db`: whether this disk holds the managed DB (the DB VM's, or a co-located app VM's).
fn disk_size_for(
    data_dir: &Path,
    disk_id: &str,
    holds_db: bool,
    cap_bytes: u64,
    whole_or_keep: bool,
) -> DiskSize {
    let (base, role) = vm_identity::split_vm_id(disk_id);
    let live = data_dir.join("hosting").join(base).join("live");
    let ask = match role {
        VmRole::App => DiskAsk::of_app(&live, holds_db),
        VmRole::Db => DiskAsk::of_db(&live),
        // Sized by its mailboxes, not here.
        VmRole::Mail => DiskAsk::default(),
    };
    let wanted = ask.mib();
    // Nothing asked: the default, whatever the quota. No growth: `ensure` is a no-op. No walk either way.
    if ask == DiskAsk::default() || ask.missing_bytes(data_dir, base, role) == 0 {
        return DiskSize::whole(wanted);
    }
    let own_bytes = disk_len(data_dir, base, role);
    let other_bytes = project_reserved_bytes(data_dir, base)
        .saturating_sub(own_bytes)
        .saturating_add(sibling_to_come(data_dir, base, role, holds_db, &live));
    let budget_mib = cap_bytes.saturating_sub(other_bytes) / MIB;
    let short_mib = wanted.saturating_sub(budget_mib);
    let kept = short_mib > 0 && whole_or_keep && ask.volumes_mib.is_some();
    DiskSize {
        mib: match kept {
            true => DATA_DISK_MIB, // `ensure` never shrinks: a larger disk stays as it is
            false => wanted.min(budget_mib).max(DATA_DISK_MIB),
        },
        short_mib,
        kept,
    }
}

/// What the project's other sized disk still has to grow to be as large as the live tree asks,
/// its creation included.
fn sibling_to_come(data_dir: &Path, base: &str, role: VmRole, holds_db: bool, live: &Path) -> u64 {
    match role {
        VmRole::App if !holds_db => DiskAsk::of_db(live).missing_bytes(data_dir, base, VmRole::Db),
        VmRole::Db if deployment_has_volumes(live) => {
            DiskAsk::of_app(live, false).missing_bytes(data_dir, base, VmRole::App)
        }
        VmRole::App | VmRole::Db | VmRole::Mail => 0,
    }
}

/// [`disk_size_for`], shedding the project's per-target build caches first when the quota cuts
/// the disk's growth short and they hold any of it (design §2.3: rebuildable, so they yield to
/// real data), then sizing again. Runs only on the growth path: a disk already at its wanted size
/// comes back unshortened, so a steady-state wake never walks or sheds. Unlike an object write
/// (which either fits or not), any shed helps a disk that takes what there is: it grows by what the
/// caches freed, even when the quota still keeps it short. One that grows whole or not at all sheds
/// them only if they hold enough.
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
    let mut size = size_off_runtime(data_dir, disk_id, holds_db, budget).await;
    if size.short_mib > 0
        && let Some(caches) = &budget.caches
    {
        let (base, _) = vm_identity::split_vm_id(disk_id);
        let held = caches.footprint_bytes(base);
        if held > 0 && (!size.kept || held / MIB >= size.short_mib) {
            let dropped = caches.drop_idle(base).await;
            info!(project = %base, disk = %disk_id, dropped, held, mib = size.mib,
                  "data disk cut short by the storage quota: per-target build caches shed");
            if dropped > 0 {
                size = size_off_runtime(data_dir, disk_id, holds_db, budget).await;
            }
        }
    }
    if size.short_mib > 0 {
        warn!(disk = %disk_id, short_mib = size.short_mib, kept = size.kept,
              "the storage quota leaves no room for the whole data disk asked for");
    }
    size.mib
}

/// [`disk_size_for`] off the async runtime (its budget walk can cover a large object store). A
/// failed task falls back to the platform floor — safe, as `ensure` never shrinks a disk.
async fn size_off_runtime(
    data_dir: &Path,
    disk_id: &str,
    holds_db: bool,
    budget: &DiskBudget,
) -> DiskSize {
    let (dd, id) = (data_dir.to_path_buf(), disk_id.to_string());
    let (cap, whole_or_keep) = (budget.cap_bytes, budget.whole_or_keep);
    tokio::task::spawn_blocking(move || disk_size_for(&dd, &id, holds_db, cap, whole_or_keep))
        .await
        .unwrap_or(DiskSize::whole(DATA_DISK_MIB))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_disk_mib_for(data_dir: &Path, disk_id: &str, holds_db: bool, cap: u64) -> u64 {
        disk_size_for(data_dir, disk_id, holds_db, cap, false).mib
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
        assert!(deployment_has_volumes(&live));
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

    /// `[volumes].size` in the three shapes, at a deploy's boot and at a wake.
    #[test]
    fn volumes_size_sizes_the_app_disk_beside_the_database() {
        const VOLUMES: (&str, &str) = ("_servers/a.json", r#"{"volumes":[{"mount":"/d"}]}"#);
        const TEN: (&str, &str) = ("_volumes.json", r#"{"size_mib":10240}"#);
        const DB4: (&str, &str) = ("_database.json", r#"{"size_mib":4096}"#);
        const ALONE4: (&str, &str) = ("_database.json", r#"{"tier":"dedicated","size_mib":4096}"#);
        const BAD: (&str, &str) = ("_volumes.json", r#"{"size_mib":-1}"#);
        // (tree, images by size, disk, cap, size at a deploy, size at a wake), all in MiB; the tree
        // itself takes a part of one.
        type Case<'a> = (
            &'a [(&'a str, &'a str)],
            &'a [(&'a str, u64)],
            &'a str,
            u64,
            u64,
            u64,
        );
        let cases: &[Case] = &[
            // Volumes only.
            (&[VOLUMES, TEN], &[], "p", 16384, 10240, 10240),
            (&[VOLUMES], &[], "p", 16384, 1024, 1024),
            (&[VOLUMES, BAD], &[], "p", 16384, 1024, 1024),
            (&[TEN], &[], "p", 16384, 1024, 1024), // no volume to size
            // Short of room: a deploy takes what there is, a wake keeps the disk.
            (&[VOLUMES, TEN], &[("p.img", 1024)], "p", 8192, 8191, 1024),
            // Grown already: neither the quota nor a smaller size matters.
            (&[VOLUMES, TEN], &[("p.img", 10240)], "p", 1, 10240, 10240),
            (&[VOLUMES], &[("p.img", 10240)], "p", 16384, 1024, 1024),
            // Co-located: both sizes on the one disk; the database's alone is as it was.
            (&[VOLUMES, TEN, DB4], &[], "p", 16384, 14336, 14336),
            (&[VOLUMES, DB4], &[], "p", 16384, 4096, 4096),
            (&[VOLUMES, DB4], &[], "p", 3073, 3072, 3072),
            // Dedicated: a disk each, and each leaves the other what it has yet to get.
            (&[VOLUMES, TEN, ALONE4], &[], "p", 16384, 10240, 10240),
            (&[VOLUMES, TEN, ALONE4], &[], "p.db", 16384, 4096, 4096),
            (&[VOLUMES, TEN, ALONE4], &[], "p", 12288, 8191, 1024),
            (&[VOLUMES, TEN, ALONE4], &[], "p.db", 12288, 2047, 2047),
            (
                &[VOLUMES, TEN, ALONE4],
                &[("p.img", 1024)],
                "p.db",
                12288,
                2047,
                2047,
            ),
        ];
        for (n, (tree, images, disk, cap, deploy, wake)) in cases.iter().enumerate() {
            let root = tempfile::tempdir().unwrap();
            let live = root.path().join("hosting/p/live");
            std::fs::create_dir_all(live.join("_servers")).unwrap();
            std::fs::create_dir(root.path().join("data-disks")).unwrap();
            for (name, body) in *tree {
                std::fs::write(live.join(name), body).unwrap();
            }
            for (name, mib) in *images {
                let image = std::fs::File::create(root.path().join("data-disks").join(name));
                image.unwrap().set_len(mib * MIB).unwrap();
            }
            let holds_db = !tree.contains(&ALONE4) || disk.ends_with(".db");
            for (whole_or_keep, mib) in [(false, deploy), (true, wake)] {
                let got = disk_size_for(root.path(), disk, holds_db, cap * MIB, whole_or_keep);
                assert_eq!(got.mib, *mib, "case {n}, wake: {whole_or_keep}");
            }
        }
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
            whole_or_keep: false,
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
