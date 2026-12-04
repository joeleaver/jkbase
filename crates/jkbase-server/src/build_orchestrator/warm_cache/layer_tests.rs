//! The Dockerfile layer cache's rules: extent hash, toolchain, rotation, quota-gated promotion,
//! `--no-cache`, and the reclaim of caches whose target is gone (design §6.3–6.4).

use super::super::lineage::{self, CacheMeta, Stale};
use super::super::promote::{Promotion, promote};
use super::super::tests::{DAY, NOW, cache_dir, create_empty, create_project, no_quota, store};
use super::super::{AttachedCache, CacheLocks, CacheRequest, attach};
use super::*;
use jkbase_control::api::DeployLockWitness;
use jkbase_orch::build_vm::ReturnedCache;
use std::io::{Seek, SeekFrom, Write};

const SIZE: u64 = 8 << 20;
const MIB: u64 = 1 << 20;

fn policy(digest: &str) -> LayerPolicy {
    LayerPolicy {
        toolchain_digest: Some(digest.into()),
    }
}

fn layer_request(digest: Option<&str>, reset: bool) -> CacheRequest {
    CacheRequest {
        key: "df-server-api-1234".into(),
        seal_captured: true,
        size_bytes: SIZE,
        layer: Some(LayerPolicy {
            toolchain_digest: digest.map(str::to_string),
        }),
        reset,
    }
}

/// A sparse `SIZE` image with `chunks` of data written at the given offsets.
fn sparse_image(path: &Path, chunks: &[(u64, &[u8])]) {
    let mut f = std::fs::File::create(path).unwrap();
    f.set_len(SIZE).unwrap();
    for (at, bytes) in chunks {
        f.seek(SeekFrom::Start(*at)).unwrap();
        f.write_all(bytes).unwrap();
    }
    f.sync_all().unwrap();
}

/// A promoted layer image at `image`: its bytes, and a `.meta` recording `digest` and its hash.
fn promoted(image: &Path, generation: &str, cold_since: u64, digest: &str) {
    sparse_image(image, &[(0, b"buildah storage"), (4 * MIB, b"a layer")]);
    let meta = promoted_meta(
        &CacheMeta::fresh(generation, cold_since),
        &policy(digest),
        image,
    )
    .unwrap()
    .unwrap();
    lineage::write_meta(image, &meta).unwrap();
}

#[test]
fn extent_hash_covers_bytes_offsets_and_length_but_not_holes() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.img");
    sparse_image(&a, &[(0, b"head"), (4 * MIB, b"tail")]);
    let h = extent_hash(&a).unwrap();
    assert_eq!(extent_hash(&a).unwrap(), h, "stable");

    // The same bytes in a second file with the same layout hash the same.
    let b = dir.path().join("b.img");
    sparse_image(&b, &[(0, b"head"), (4 * MIB, b"tail")]);
    assert_eq!(extent_hash(&b).unwrap(), h);

    // A flipped byte, a moved extent, or another length all change it.
    sparse_image(&b, &[(0, b"heaD"), (4 * MIB, b"tail")]);
    assert_ne!(extent_hash(&b).unwrap(), h, "content");
    sparse_image(&b, &[(0, b"head"), (5 * MIB, b"tail")]);
    assert_ne!(extent_hash(&b).unwrap(), h, "offset");
    sparse_image(&b, &[(0, b"head"), (4 * MIB, b"tail")]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&b)
        .unwrap()
        .set_len(SIZE + MIB)
        .unwrap();
    assert_ne!(extent_hash(&b).unwrap(), h, "length");

    // An all-hole file hashes, and a symlink is never followed.
    let empty = dir.path().join("empty.img");
    std::fs::File::create(&empty)
        .unwrap()
        .set_len(SIZE)
        .unwrap();
    assert!(extent_hash(&empty).is_ok());
    let link = dir.path().join("link.img");
    std::os::unix::fs::symlink(&a, &link).unwrap();
    assert!(extent_hash(&link).is_err());
}

#[test]
fn check_file_needs_the_size_the_toolchain_and_room() {
    let mut meta = CacheMeta::fresh("g", NOW);
    meta.toolchain_digest = Some("sha256:one".into());
    let ok = |m: &CacheMeta, p: &LayerPolicy, len, alloc| check_file(m, p, SIZE, len, alloc);
    assert_eq!(ok(&meta, &policy("sha256:one"), SIZE, MIB), Ok(()));
    assert_eq!(
        ok(&meta, &policy("sha256:one"), SIZE / 2, MIB),
        Err(Stale::Resized)
    );
    assert_eq!(
        ok(&meta, &policy("sha256:two"), SIZE, MIB),
        Err(Stale::ToolchainChanged),
        "rebaked toolchain"
    );
    let unknown = LayerPolicy {
        toolchain_digest: None,
    };
    assert_eq!(
        ok(&meta, &unknown, SIZE, MIB),
        Err(Stale::ToolchainChanged),
        "unknown now"
    );
    let unrecorded = CacheMeta::fresh("g", NOW);
    assert_eq!(
        ok(&unrecorded, &policy("sha256:one"), SIZE, MIB),
        Err(Stale::ToolchainChanged),
        "unknown then"
    );
    assert_eq!(
        ok(&meta, &policy("sha256:one"), SIZE, SIZE * 3 / 4),
        Ok(()),
        "exactly 75 % stays"
    );
    assert_eq!(
        ok(&meta, &policy("sha256:one"), SIZE, SIZE * 3 / 4 + 1),
        Err(Stale::Rotate)
    );
}

#[test]
fn must_rotate_past_three_quarters() {
    let g = 16u64 << 30;
    assert!(!must_rotate(0, g));
    assert!(!must_rotate(12 << 30, g));
    assert!(must_rotate((12 << 30) + 1, g));
    assert!(must_rotate(u64::MAX, g), "no overflow");
}

#[test]
fn attach_keeps_a_layer_image_whose_record_still_matches() {
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("df-server-api-1234.sealcap.img");
    promoted(&image, "g", NOW - DAY, "sha256:tc");
    let bytes = std::fs::read(&image).unwrap();
    let a = attach(
        &image,
        &layer_request(Some("sha256:tc"), false),
        "g",
        NOW,
        |_| panic!("a valid layer image is not recreated"),
    )
    .unwrap();
    assert_eq!(std::fs::read(&image).unwrap(), bytes);
    assert_eq!(
        a.logical_bytes, SIZE,
        "the VM's RLIMIT_FSIZE follows the image"
    );
    assert_eq!(a.lineage.cold_since, NOW - DAY);
    assert_eq!(a.layer, Some(policy("sha256:tc")));
}

/// Something done to a promoted layer image (or its `.meta`) at rest.
type Tamper = fn(&Path);

#[test]
fn attach_drops_a_layer_image_on_any_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("df-server-api-1234.sealcap.img");
    let new_empty = |path: &Path| {
        sparse_image(path, &[]);
        Ok(())
    };
    let cases: [(&str, Tamper); 5] = [
        ("tampered at rest", |img| {
            let mut f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
            f.write_all(b"X").unwrap();
        }),
        ("hash missing", |img| {
            let mut m: CacheMeta =
                serde_json::from_slice(&lineage::read_meta(img).unwrap()).unwrap();
            m.extent_hash = None;
            lineage::write_meta(img, &m).unwrap();
        }),
        ("toolchain rebaked", |img| {
            let mut m: CacheMeta =
                serde_json::from_slice(&lineage::read_meta(img).unwrap()).unwrap();
            m.toolchain_digest = Some("sha256:old".into());
            lineage::write_meta(img, &m).unwrap();
        }),
        ("over 75 % allocated", |img| {
            let mut f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
            f.write_all(&vec![7u8; (SIZE * 7 / 8) as usize]).unwrap();
            f.sync_all().unwrap();
            // Re-record so only the size rule can object.
            let mut m: CacheMeta =
                serde_json::from_slice(&lineage::read_meta(img).unwrap()).unwrap();
            m.extent_hash = Some(extent_hash(img).unwrap());
            lineage::write_meta(img, &m).unwrap();
        }),
        ("aged", |img| {
            let mut m: CacheMeta =
                serde_json::from_slice(&lineage::read_meta(img).unwrap()).unwrap();
            m.cold_since = NOW - 8 * DAY;
            lineage::write_meta(img, &m).unwrap();
        }),
    ];
    for (what, spoil) in cases {
        promoted(&image, "g", NOW - DAY, "sha256:tc");
        spoil(&image);
        let a = attach(
            &image,
            &layer_request(Some("sha256:tc"), false),
            "g",
            NOW,
            new_empty,
        )
        .unwrap();
        assert_eq!(
            extent_hash(&image).unwrap(),
            {
                let probe = image.with_file_name("probe.img");
                sparse_image(&probe, &[]);
                extent_hash(&probe).unwrap()
            },
            "{what}: replaced by an empty image"
        );
        assert!(
            !lineage::meta_path(&image).exists(),
            "{what}: stale record gone"
        );
        assert_eq!(
            a.lineage,
            CacheMeta::fresh("g", NOW),
            "{what}: a new lineage starts now"
        );
    }
}

#[test]
fn no_cache_resets_and_an_unknown_toolchain_attaches_nothing() {
    let root = tempfile::tempdir().unwrap();
    let image = cache_dir(root.path(), "p").join("df-server-api-1234.sealcap.img");
    promoted(&image, "g", NOW - DAY, "sha256:tc");
    let a = attach(
        &image,
        &layer_request(Some("sha256:tc"), true),
        "g",
        NOW,
        |p| {
            sparse_image(p, &[]);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(a.lineage.cold_since, NOW, "--no-cache starts a new lineage");

    // A warm cache resets the same way.
    let warm_image = cache_dir(root.path(), "p").join("node.img");
    std::fs::write(&warm_image, b"warm").unwrap();
    lineage::write_meta(&warm_image, &CacheMeta::fresh("g", NOW - DAY)).unwrap();
    let mut req = super::super::tests::warm();
    req.reset = true;
    attach(&warm_image, &req, "g", NOW, create_empty).unwrap();
    assert_eq!(std::fs::read(&warm_image).unwrap(), b"empty");

    // No toolchain digest: the old image goes and nothing is created in its place.
    promoted(&image, "g", NOW - DAY, "sha256:tc");
    let none = attach(&image, &layer_request(None, false), "g", NOW, |_| {
        panic!("not created")
    });
    assert!(none.is_err());
    assert!(!image.exists() && !lineage::meta_path(&image).exists());
}

/// A build of project `p` attached a layer cache under `g` and its VM captured `bytes`.
fn layer_build(root: &Path, g: &str) -> (AttachedCache, ReturnedCache) {
    let dir = cache_dir(root, "p");
    let image = dir.join("df-server-api-1234.sealcap.img");
    let capture = dir.join("df-server-api-1234.sealcap.img.sealed-9-9");
    sparse_image(
        &capture,
        &[(0, b"base image"), (2 * MIB, &vec![1u8; MIB as usize])],
    );
    let attached = AttachedCache {
        image,
        lineage: CacheMeta::fresh(g, NOW - 2 * DAY),
        logical_bytes: SIZE,
        layer: Some(policy("sha256:tc")),
    };
    (
        attached,
        ReturnedCache {
            path: capture,
            sealed: true,
        },
    )
}

#[tokio::test]
async fn layer_promotion_records_the_toolchain_and_extent_hash() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let (attached, r) = layer_build(root.path(), &g);
    let want_hash = extent_hash(&r.path).unwrap();
    let (_held, lock) = DeployLockWitness::standalone();
    let out = promote(
        &store,
        "p",
        &attached,
        Some(r.clone()),
        &lock,
        &no_quota(root.path()),
    )
    .await;
    assert_eq!(out, Promotion::Promoted);
    assert!(!r.path.exists());
    let m = lineage::validate(&attached.image, Some(&g), NOW).unwrap();
    assert_eq!(m.cold_since, NOW - 2 * DAY);
    assert_eq!(m.toolchain_digest.as_deref(), Some("sha256:tc"));
    assert_eq!(m.extent_hash.as_deref(), Some(want_hash.as_str()));
    assert_eq!(
        validate(&attached.image, &m, &policy("sha256:tc"), SIZE),
        Ok(()),
        "the next build attaches it"
    );
}

#[tokio::test]
async fn layer_promotion_refused_past_the_storage_quota() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let (attached, r) = layer_build(root.path(), &g);
    // The capture is already in buildcache/p/, so the footprint counts it.
    let gate = QuotaGate {
        cap_bytes: MIB / 2,
        ..no_quota(root.path())
    };
    let footprint = gate.over("p").expect("over with the capture counted");
    assert!(footprint > MIB, "the capture's allocated blocks count");
    let (_held, lock) = DeployLockWitness::standalone();
    let out = promote(&store, "p", &attached, Some(r.clone()), &lock, &gate).await;
    assert_eq!(out, Promotion::OverQuota { footprint });
    assert!(!r.path.exists(), "the capture is deleted");
    assert!(!attached.image.exists() && !lineage::meta_path(&attached.image).exists());
    // The same capture under a quota it fits is kept.
    let (attached, r) = layer_build(root.path(), &g);
    let roomy = QuotaGate {
        cap_bytes: 64 * MIB,
        ..no_quota(root.path())
    };
    assert_eq!(roomy.over("p"), None);
    assert_eq!(
        promote(&store, "p", &attached, Some(r), &lock, &roomy).await,
        Promotion::Promoted
    );
}

#[tokio::test]
async fn quota_gate_counts_the_larger_of_live_and_staged() {
    let root = tempfile::tempdir().unwrap();
    let staged = root.path().join("staged");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("layer.erofs"), vec![3u8; 2 * MIB as usize]).unwrap();
    let gate = QuotaGate {
        cap_bytes: MIB,
        ..no_quota(root.path())
    };
    assert!(
        gate.over("p").is_some(),
        "the deployment being staged counts"
    );
    let gate = QuotaGate {
        cap_bytes: 4 * MIB,
        ..no_quota(root.path())
    };
    assert_eq!(gate.over("p"), None);
}

#[tokio::test]
async fn orphan_layer_caches_are_pruned_and_live_ones_kept() {
    let root = tempfile::tempdir().unwrap();
    let dir = cache_dir(root.path(), "p");
    let put = |name: &str| {
        let image = dir.join(name);
        std::fs::write(&image, b"img").unwrap();
        lineage::write_meta(&image, &CacheMeta::fresh("g", NOW)).unwrap();
        image
    };
    let live = put("df-server-api-1111.sealcap.img");
    let gone = put("df-server-old-2222.sealcap.img");
    let busy = put("df-server-busy-3333.sealcap.img");
    let lang = put("node.img");
    let locks = CacheLocks::default();
    let busy_lock = super::super::lock_for(&locks, "p/df-server-busy-3333").await;
    let _held = busy_lock.lock().await;
    let pruned = super::super::prune_orphan_layer_caches(
        &dir,
        "p",
        &locks,
        &["df-server-api-1111".to_string()],
    )
    .await;
    assert_eq!(pruned, 1);
    assert!(live.exists() && lineage::meta_path(&live).exists());
    assert!(!gone.exists() && !lineage::meta_path(&gone).exists());
    assert!(busy.exists(), "a held cache is left alone");
    assert!(
        lang.exists(),
        "language caches aren't the layer reclaim's business"
    );
}

#[tokio::test]
async fn the_sweep_ages_out_an_idle_layer_cache() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let g = create_project(&store, "p");
    let dir = cache_dir(root.path(), "p");
    let young = dir.join("df-server-a-1.sealcap.img");
    let old = dir.join("df-server-b-2.sealcap.img");
    promoted(&young, &g, NOW - DAY, "sha256:tc");
    promoted(&old, &g, NOW - 8 * DAY, "sha256:tc");
    let reaped = super::super::sweep::sweep(root.path(), &store, &CacheLocks::default(), NOW).await;
    assert_eq!(reaped, 1);
    assert!(young.exists() && !old.exists());
}
