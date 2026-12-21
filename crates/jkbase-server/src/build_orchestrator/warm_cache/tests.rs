//! Lineage, attach, promotion and sweep of build cache images (design §6.2–6.3).

use super::layer::QuotaGate;
use super::lineage::{self, CacheMeta, MAX_LINEAGE_AGE, Stale, check};
use super::promote::Promotion;
use super::{AttachedCache, CacheLocks, CacheRequest, attach, key_of, promote};
use jkbase_control::api::DeployLockWitness;
use jkbase_control::store::{Project, ProjectState, Store};
use jkbase_orch::build_vm::ReturnedCache;
use std::path::{Path, PathBuf};

pub(super) const DAY: u64 = 24 * 3600;
pub(super) const NOW: u64 = 1_000 * DAY;

fn meta(generation: &str, cold_since: u64) -> Vec<u8> {
    serde_json::to_vec(&CacheMeta::fresh(generation, cold_since)).unwrap()
}

pub(super) fn store(dir: &Path) -> Store {
    Store::open(&dir.join("db.redb")).unwrap()
}

pub(super) fn create_project(store: &Store, id: &str) -> String {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    store.project_generation(id).unwrap().unwrap()
}

/// A stand-in for `build_empty_ext4`: an "empty" image is the bytes `empty`.
pub(super) fn create_empty(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, b"empty")?;
    Ok(())
}

/// A language warm cache's request (no layer rules).
pub(super) fn warm() -> CacheRequest {
    CacheRequest {
        key: "k".into(),
        seal_captured: false,
        size_bytes: 5,
        layer: None,
        reset: false,
    }
}

/// A gate no test project is near.
pub(super) fn no_quota(root: &Path) -> QuotaGate {
    QuotaGate {
        data_dir: root.to_path_buf(),
        staged: root.join("staged"),
        cap_bytes: u64::MAX,
    }
}

/// What a build attached at `image` under `lineage`, as a warm cache.
fn attached(image: &Path, lineage: CacheMeta) -> AttachedCache {
    AttachedCache {
        image: image.to_path_buf(),
        lineage,
        logical_bytes: 5,
        layer: None,
    }
}

pub(super) fn cache_dir(root: &Path, project: &str) -> PathBuf {
    let d = root.join("buildcache").join(project);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn check_accepts_only_a_current_young_record() {
    assert_eq!(check(None, Some("g"), NOW), Err(Stale::MissingMeta));
    assert_eq!(
        check(Some(b"{not json"), Some("g"), NOW),
        Err(Stale::Unreadable)
    );
    assert_eq!(check(Some(b""), Some("g"), NOW), Err(Stale::Unreadable));
    let m = meta("g", NOW - DAY);
    assert_eq!(
        check(Some(&m), Some("other"), NOW),
        Err(Stale::OtherGeneration)
    );
    assert_eq!(
        check(Some(&m), None, NOW),
        Err(Stale::OtherGeneration),
        "a gone project matches nothing"
    );
    assert_eq!(
        check(Some(&m), Some("g"), NOW).unwrap().cold_since,
        NOW - DAY
    );
    let limit = NOW - MAX_LINEAGE_AGE.as_secs();
    assert!(
        check(Some(&meta("g", limit)), Some("g"), NOW).is_ok(),
        "exactly 7 days still counts"
    );
    assert_eq!(
        check(Some(&meta("g", limit - 1)), Some("g"), NOW),
        Err(Stale::Aged)
    );
    assert_eq!(
        check(Some(&meta("g", NOW + 60)), Some("g"), NOW),
        Err(Stale::Aged),
        "never forever-young"
    );
    // Room for the layer cache's fields: a record carrying them still reads.
    let extended =
        br#"{"generation":"g","cold_since":1,"toolchain_digest":"d","extent_hash":"h","new":1}"#;
    assert!(check(Some(extended), Some("g"), 2).is_ok());
}

#[test]
fn attach_keeps_a_valid_image_and_its_lineage() {
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("rust.sealcap.img");
    std::fs::write(&image, b"warm").unwrap();
    lineage::write_meta(&image, &CacheMeta::fresh("g", NOW - 3 * DAY)).unwrap();
    let a = attach(&image, &warm(), "g", NOW, |_| {
        panic!("a valid image is not recreated")
    })
    .unwrap();
    assert_eq!(std::fs::read(&image).unwrap(), b"warm");
    assert_eq!(
        a.lineage.cold_since,
        NOW - 3 * DAY,
        "cold_since is copied forward, not reset"
    );
    assert_eq!(a.lineage.generation, "g");
}

#[test]
fn attach_drops_an_image_longer_than_the_cache_size() {
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("rust.img");
    std::fs::write(&image, b"grown past it").unwrap();
    lineage::write_meta(&image, &CacheMeta::fresh("g", NOW - DAY)).unwrap();
    let a = attach(&image, &warm(), "g", NOW, create_empty).unwrap();
    assert_eq!(
        std::fs::read(&image).unwrap(),
        b"empty",
        "its build's slot holds only the cache size"
    );
    assert_eq!(
        a.lineage,
        CacheMeta::fresh("g", NOW),
        "a new lineage starts now"
    );
}

#[test]
fn attach_drops_on_missing_mismatched_or_aged_meta() {
    let root = tempfile::tempdir().unwrap();
    let dir = cache_dir(root.path(), "p");
    let image = dir.join("node.img");
    let cases: [(&str, Option<CacheMeta>); 4] = [
        ("missing", None),
        (
            "other generation",
            Some(CacheMeta::fresh("previous-tenant", NOW - DAY)),
        ),
        ("aged", Some(CacheMeta::fresh("g", NOW - 8 * DAY))),
        ("unparseable", Some(CacheMeta::fresh("g", NOW))), // overwritten below
    ];
    for (what, record) in cases {
        std::fs::write(&image, b"poisoned").unwrap();
        let _ = std::fs::remove_file(lineage::meta_path(&image));
        if let Some(r) = &record {
            lineage::write_meta(&image, r).unwrap();
        }
        if what == "unparseable" {
            std::fs::write(lineage::meta_path(&image), b"\x00torn").unwrap();
        }
        let a = attach(&image, &warm(), "g", NOW, create_empty).unwrap();
        assert_eq!(
            std::fs::read(&image).unwrap(),
            b"empty",
            "{what}: image replaced by an empty one"
        );
        assert!(
            !lineage::meta_path(&image).exists(),
            "{what}: stale meta gone"
        );
        assert_eq!(
            a.lineage,
            CacheMeta::fresh("g", NOW),
            "{what}: a new lineage starts now"
        );
    }
    // A capture stranded by a cancelled run is swept at attach.
    let stranded = dir.join("node.img.sealed-1-2");
    std::fs::write(&stranded, b"x").unwrap();
    attach(&image, &warm(), "g", NOW, create_empty).unwrap();
    assert!(!stranded.exists());
}

#[test]
fn attach_never_uses_a_symlinked_image() {
    let root = tempfile::tempdir().unwrap();
    let dir = cache_dir(root.path(), "p");
    let target = root.path().join("elsewhere.img");
    std::fs::write(&target, b"other").unwrap();
    let image = dir.join("go.img");
    std::os::unix::fs::symlink(&target, &image).unwrap();
    lineage::write_meta(&image, &CacheMeta::fresh("g", NOW)).unwrap();
    attach(&image, &warm(), "g", NOW, create_empty).unwrap();
    assert!(std::fs::symlink_metadata(&image).unwrap().is_file());
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"other",
        "the link target is untouched"
    );
}

/// A build attached `image` under the current generation, ran, and handed back `bytes`.
fn returned(dir: &Path, bytes: &[u8]) -> ReturnedCache {
    let path = dir.join("rust.sealcap.img.sealed-9-9");
    std::fs::write(&path, bytes).unwrap();
    ReturnedCache { path, sealed: true }
}

#[tokio::test]
async fn promotion_installs_image_then_meta_with_the_lineage_copied_forward() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let dir = cache_dir(root.path(), "p");
    let image = dir.join("rust.sealcap.img");
    let lineage_in = CacheMeta::fresh(&g, NOW - 2 * DAY);
    let (_held, lock) = DeployLockWitness::standalone();
    let r = returned(&dir, b"captured");
    let gate = no_quota(root.path());
    let out = promote(
        &store,
        "p",
        &attached(&image, lineage_in),
        Some(r.clone()),
        &lock,
        &gate,
    )
    .await;
    assert_eq!(out, Promotion::Promoted);
    assert_eq!(std::fs::read(&image).unwrap(), b"captured");
    assert!(!r.path.exists());
    let m = lineage::validate(&image, Some(&g), NOW).unwrap();
    assert_eq!(
        m.cold_since,
        NOW - 2 * DAY,
        "cold_since unchanged by promotion"
    );
}

#[tokio::test]
async fn promotion_drops_when_the_project_is_gone_or_recreated() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let dir = cache_dir(root.path(), "p");
    let image = dir.join("rust.sealcap.img");
    let attached = attached(&image, CacheMeta::fresh(&g, NOW));
    let gate = no_quota(root.path());
    let (_held, lock) = DeployLockWitness::standalone();

    // Deleted while the build ran.
    store.delete_project("p").unwrap();
    let r = returned(&dir, b"tenant A");
    let out = promote(&store, "p", &attached, Some(r.clone()), &lock, &gate).await;
    assert_eq!(out, Promotion::Dropped);
    assert!(
        !image.exists() && !r.path.exists(),
        "nothing of tenant A's build persists"
    );

    // ...and re-registered (by anyone) before the build finished.
    let g2 = create_project(&store, "p");
    assert_ne!(g, g2);
    let r = returned(&dir, b"tenant A");
    let out = promote(&store, "p", &attached, Some(r.clone()), &lock, &gate).await;
    assert_eq!(out, Promotion::Dropped);
    assert!(!image.exists() && !r.path.exists());
    assert!(!lineage::meta_path(&image).exists());
}

#[tokio::test]
async fn promotion_drops_outside_the_deploy_lock() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let dir = cache_dir(root.path(), "p");
    let image = dir.join("rust.sealcap.img");
    let (held, lock) = DeployLockWitness::standalone();
    drop(held);
    let r = returned(&dir, b"late");
    let gate = no_quota(root.path());
    let out = promote(
        &store,
        "p",
        &attached(&image, CacheMeta::fresh(&g, NOW)),
        Some(r.clone()),
        &lock,
        &gate,
    )
    .await;
    assert_eq!(out, Promotion::Dropped);
    assert!(!image.exists() && !r.path.exists());
}

#[tokio::test]
async fn nothing_returned_leaves_the_cache_and_sweeps_leftovers() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let dir = cache_dir(root.path(), "p");
    let image = dir.join("node.img");
    std::fs::write(&image, b"warm").unwrap();
    lineage::write_meta(&image, &CacheMeta::fresh(&g, NOW)).unwrap();
    let stray = dir.join("node.img.returned-1-1");
    std::fs::write(&stray, b"x").unwrap();
    let (_held, lock) = DeployLockWitness::standalone();
    let gate = no_quota(root.path());
    let out = promote(
        &store,
        "p",
        &attached(&image, CacheMeta::fresh(&g, NOW)),
        None,
        &lock,
        &gate,
    )
    .await;
    assert_eq!(out, Promotion::NothingReturned);
    assert_eq!(std::fs::read(&image).unwrap(), b"warm");
    assert!(!stray.exists());
}

#[test]
fn crash_between_image_and_meta_reads_as_cold() {
    // The promotion order leaves, at worst, an image with no `.meta`: attach then drops it.
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("rust.sealcap.img");
    std::fs::write(&image, b"new image, meta never written").unwrap();
    assert_eq!(
        lineage::validate(&image, Some("g"), NOW),
        Err(Stale::MissingMeta)
    );
}

#[test]
fn key_of_inverts_image_names() {
    assert_eq!(key_of("rust.sealcap.img"), Some("rust"));
    assert_eq!(key_of("node.img"), Some("node"));
    assert_eq!(key_of("df-api.sealcap.img"), Some("df-api"));
    assert_eq!(key_of("node.meta"), None);
}

#[tokio::test]
async fn sweep_ages_out_idle_and_foreign_caches_and_skips_busy_ones() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "live");
    let dir = cache_dir(root.path(), "live");
    let put = |dir: &Path, name: &str, m: Option<CacheMeta>| {
        let image = dir.join(name);
        std::fs::write(&image, b"img").unwrap();
        if let Some(m) = m {
            lineage::write_meta(&image, &m).unwrap();
        }
        image
    };
    let fresh = put(&dir, "node.img", Some(CacheMeta::fresh(&g, NOW - DAY)));
    let aged = put(
        &dir,
        "rust.sealcap.img",
        Some(CacheMeta::fresh(&g, NOW - 8 * DAY)),
    );
    let bare = put(&dir, "go.img", None);
    let busy = put(&dir, "bun.img", Some(CacheMeta::fresh(&g, NOW - 30 * DAY)));
    let orphan_meta = dir.join("python.meta");
    std::fs::write(&orphan_meta, meta(&g, NOW)).unwrap();
    let torn_tmp = dir.join("node.meta.tmp-77");
    std::fs::write(&torn_tmp, b"{").unwrap();
    // A slug whose previous incarnation's cache survived an interrupted purge.
    let foreign = put(
        &cache_dir(root.path(), "gone"),
        "node.img",
        Some(CacheMeta::fresh("old", NOW)),
    );

    let locks = CacheLocks::default();
    let busy_lock = super::lock_for(&locks, "live/bun").await;
    let _building = busy_lock.lock().await;

    let reaped = super::sweep::sweep(root.path(), &store, &locks, NOW).await;
    assert_eq!(reaped, 3, "aged + bare + foreign");
    assert!(
        fresh.exists() && lineage::meta_path(&fresh).exists(),
        "a young current cache stays"
    );
    assert!(
        !aged.exists() && !lineage::meta_path(&aged).exists(),
        "an idle project's lineage still ages out"
    );
    assert!(!bare.exists());
    assert!(
        !foreign.exists(),
        "another incarnation's cache goes before anyone attaches it"
    );
    assert!(busy.exists(), "a cache a build holds is left to that build");
    assert!(!orphan_meta.exists() && !torn_tmp.exists());
}

#[tokio::test]
async fn sweep_reaps_per_target_entries_of_other_incarnations() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "live");
    let layer = root.path().join("layer");
    std::fs::write(&layer, b"erofs").unwrap();
    let record = |project: &str, generation: &str, key: &str| {
        crate::build_cache::TargetCache::new(root.path(), project, "server-api", generation)
            .store(
                key,
                crate::build_cache::CachedArtifact::Static,
                &[("static.tar.gz", &layer)],
                1,
                None,
            )
            .unwrap();
    };
    record("live", &g, "mine");
    record("live", "previous-incarnation", "theirs");
    record("gone", "old", "k"); // an unregistered slug whose purge failed

    let reaped = super::sweep::sweep(
        root.path(),
        &store,
        &CacheLocks::default(),
        lineage::unix_now(),
    )
    .await;
    assert_eq!(reaped, 2, "foreign entry + the unregistered project's");
    let live = cache_dir(root.path(), "live").join("targets/server-api");
    assert!(live.join("mine").exists() && !live.join("theirs").exists());
    assert!(!cache_dir(root.path(), "gone").join("targets").exists());
}
