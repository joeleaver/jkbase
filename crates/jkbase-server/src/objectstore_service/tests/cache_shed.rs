//! Per-target build caches yield to object writes (design §2.3): a PUT refused for the storage
//! quota that fits without them sheds them and goes through; one that wouldn't fit anyway, or
//! is refused for another cap, leaves them be.

use super::*;
use crate::build_orchestrator::ProjectLayerCaches;

const MIB: usize = 1 << 20;

struct Fixture {
    dir: PathBuf,
    app: Router,
    akid: String,
    secret: String,
    caches: PathBuf,
}

/// A project under an 8 MiB quota (its empty store's index takes ~1.5 MiB) holding 4 MiB of per-target caches (a Dockerfile layer cache
/// and a compile cache) and a language warm cache, with a bucket. `shed` wires the caches in.
async fn fixture(tag: &str, shed: bool, max_objects: Option<u64>) -> Fixture {
    let dir = tmp(tag);
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 8 * MIB as u64;
    if let Some(n) = max_objects {
        q.max_objects = n;
    }
    store.set_quota("proj", &q).unwrap();
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let data = dir.join("data");
    let caches = data.join("buildcache").join("proj");
    std::fs::create_dir_all(&caches).unwrap();
    for (name, len) in [
        ("df-api-1.sealcap.img", 3 * MIB),
        ("cc-web-2.img", MIB),
        ("node.img", MIB / 2),
    ] {
        std::fs::write(caches.join(name), vec![7u8; len]).unwrap();
    }
    let layer_caches: Option<Arc<dyn LayerCaches>> = shed.then(|| {
        Arc::new(ProjectLayerCaches::new(data.clone(), Arc::default())) as Arc<dyn LayerCaches>
    });
    let svc = Arc::new(
        ObjectStoreService::new(data, store, "storage.test".to_string(), Default::default())
            .with_layer_caches(layer_caches),
    );
    let app = svc.into_router();
    let f = Fixture {
        dir,
        app,
        akid: a.access_key_id,
        secret: a.secret_key,
        caches,
    };
    assert_eq!(f.put("/bkt", "").await.0, StatusCode::OK);
    f
}

impl Fixture {
    async fn put(&self, path: &str, body: &str) -> (StatusCode, String) {
        let req = signed("PUT", path, &self.akid, &self.secret, body);
        status_body(self.app.clone().oneshot(req).await.unwrap()).await
    }

    fn has(&self, name: &str) -> bool {
        self.caches.join(name).exists()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_write_that_fits_without_the_caches_sheds_them_and_lands() {
    let body = "x".repeat(3 * MIB);
    // Unwired, the caches cost the write: the baseline the shed has to beat.
    let f = fixture("shed-off", false, None).await;
    let (st, b) = f.put("/bkt/o", &body).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(b.contains("QuotaExceeded"), "{b}");
    drop(f);

    let f = fixture("shed-on", true, None).await;
    let (st, b) = f.put("/bkt/o", &body).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!f.has("df-api-1.sealcap.img") && !f.has("cc-web-2.img"));
    assert!(
        f.has("node.img"),
        "language warm caches aren't per-target: they stay"
    );
    // The re-walk took the freed bytes in, and the write's own bytes count from here on.
    let (st, b) = f.put("/bkt/o2", &"x".repeat(MIB)).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = f.put("/bkt/o3", &body).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
}

#[tokio::test]
async fn a_write_refused_anyway_keeps_the_caches() {
    // Over the cap even without the caches: shedding them would buy only a cold rebuild.
    let f = fixture("shed-futile", true, None).await;
    let (st, b) = f.put("/bkt/o", &"x".repeat(7 * MIB)).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(f.has("df-api-1.sealcap.img") && f.has("cc-web-2.img"));
    drop(f);

    // Over the object count as well: the bytes would fit without the caches, the object never.
    let f = fixture("shed-count", true, Some(1)).await;
    assert_eq!(f.put("/bkt/a", "y").await.0, StatusCode::OK);
    let (st, b) = f.put("/bkt/o", &"x".repeat(3 * MIB)).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(f.has("df-api-1.sealcap.img") && f.has("cc-web-2.img"));
    // An overwrite adds no object, so the count can't refuse it: that one sheds and lands.
    let (st, b) = f.put("/bkt/a", &"x".repeat(3 * MIB)).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!f.has("df-api-1.sealcap.img") && !f.has("cc-web-2.img"));
}

/// A delete that lands while a quota walk runs must not keep the older sample in force: the
/// walk's figures are adopted (so a tenant streaming deletes can't pin a stale, low base and
/// write past its cap), but left stale so the next check re-walks and credits the freed space.
#[test]
fn a_walk_overtaken_by_an_invalidation_is_adopted_but_stays_stale() {
    let stale = Instant::now().checked_sub(QUOTA_TTL * 2).unwrap();
    let mut u = Usage {
        base_bytes: 0,
        base_objects: 0,
        base_buckets: 0,
        sampled_at: stale,
        reserved_bytes: 5,
        reserved_objects: 1,
        reserved_buckets: 0,
        epoch: 7,
    };
    // The walk began at epoch 6; a delete bumped it to 7 while it ran.
    u.adopt_walk(6, 10 << 30, 3, 1);
    assert_eq!((u.base_bytes, u.base_objects, u.base_buckets), (10 << 30, 3, 1));
    assert_eq!((u.reserved_bytes, u.reserved_objects), (0, 0));
    assert!(u.sampled_at.elapsed() > QUOTA_TTL, "left stale: the next check walks again");

    // An un-overtaken walk is installed fresh.
    u.adopt_walk(7, 9 << 30, 2, 1);
    assert_eq!(u.base_bytes, 9 << 30);
    assert!(u.sampled_at.elapsed() <= QUOTA_TTL);

    // A fresher concurrent refresh is never clobbered.
    u.adopt_walk(7, 1, 1, 1);
    assert_eq!(u.base_bytes, 9 << 30);
}
