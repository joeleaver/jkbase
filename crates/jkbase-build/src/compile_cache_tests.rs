use super::*;
use std::path::PathBuf;

fn tc(stem: &str) -> PathBuf {
    PathBuf::from(format!("/var/jkbase/toolchains/{stem}.ext4"))
}

#[test]
fn only_sealed_rust_and_trunk_builds_with_a_seal_captured_warm_cache_ask() {
    let ask = |t: &str, net: bool, warm: bool| {
        request("server-api-1", &tc(t), Some("sha256:tc"), 4 << 30, net, warm, false)
    };
    let r = ask("rust", true, true).expect("a sealed rust build asks");
    assert_eq!(r.key, "cc-server-api-1");
    assert_eq!(r.size_bytes, 8 << 30, "twice the scratch drive");
    assert!(!r.seal_captured, "kept as the guest left it");
    assert_eq!(
        r.layer.unwrap().toolchain_digest.as_deref(),
        Some("sha256:tc"),
        "bound to its toolchain"
    );
    assert!(ask("trunk", true, true).is_some());
    for t in ["jkbuild-function", "node", "dockerfile", "go"] {
        assert!(ask(t, true, true).is_none(), "{t}");
    }
    assert!(ask("rust", false, true).is_none(), "no seal without a build network");
    assert!(ask("rust", true, false).is_none(), "no seal-captured warm cache attached");
    let reset = request("t", &tc("rust"), None, 1, true, true, true).unwrap();
    assert!(reset.reset, "--no-cache resets it");
}

#[test]
fn the_compile_cache_prefix_is_reserved() {
    use super::super::dockerfile::warm_cache_language;
    assert!(layer::is_per_target_key(&key("x")));
    assert!(layer::is_per_target_key("df-x"));
    assert!(!layer::is_per_target_key("rust"));
    assert_eq!(warm_cache_language(false, Some("cc-x")), None, "no language may alias it");
    assert_eq!(warm_cache_language(false, Some("rust")).as_deref(), Some("rust"));
}

#[tokio::test]
async fn orphan_compile_caches_are_pruned_with_the_layer_caches() {
    use super::super::warm_cache::{CacheLocks, lineage, prune_orphan_layer_caches};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("p");
    std::fs::create_dir_all(&dir).unwrap();
    let put = |name: &str| {
        let image = dir.join(name);
        std::fs::write(&image, b"img").unwrap();
        lineage::write_meta(&image, &lineage::CacheMeta::fresh("g", 1)).unwrap();
        image
    };
    let live = put("cc-server-api-1.img");
    let gone = put("cc-server-old-2.img");
    let warm = put("rust.sealcap.img");
    let pruned =
        prune_orphan_layer_caches(&dir, "p", &CacheLocks::default(), &[key("server-api-1")]).await;
    assert_eq!(pruned, 1);
    assert!(live.exists() && !gone.exists() && !lineage::meta_path(&gone).exists());
    assert!(warm.exists(), "the warm cache is not a per-target cache");
}

#[test]
fn a_try_reservation_never_queues_and_skips_when_it_does_not_fit() {
    use crate::build_disk_budget::{BuildDiskBudget, DiskSample, FixedProbe};
    let budget = BuildDiskBudget::new(
        std::sync::Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 10,
            reserve_bytes: 0,
        }))),
        std::time::Duration::from_secs(1),
    );
    let held = budget.reserve_now("tenant:a", 8).expect("fits");
    assert!(budget.reserve_now("tenant:b", 4).is_none(), "doesn't fit: skipped, not queued");
    assert_eq!(budget.queued(), 0);
    drop(held);
    assert!(budget.reserve_now("tenant:b", 4).is_some());
}
