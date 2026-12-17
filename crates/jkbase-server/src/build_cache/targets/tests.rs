//! Per-target entries: verification, pruning, and the incarnation rule (P0-BC-1).

use super::*;
use jkbase_control::store::{Project, ProjectState};

fn create_project(store: &Store, id: &str) -> String {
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

fn artifact() -> CachedArtifact {
    CachedArtifact::Server {
        app_file: format!("sha256-{}.erofs", "a".repeat(64)),
        app_digest: "sha256:x".into(),
        cmd: vec!["/app/cloud".into()],
        env: HashMap::new(),
        working_dir: "/app".into(),
        resolved_language: Some("rust".into()),
    }
}

/// `(data dir, a file to cache)`.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let layer = root.path().join("art/layer");
    std::fs::create_dir_all(layer.parent().unwrap()).unwrap();
    std::fs::write(&layer, "erofs bytes").unwrap();
    (root, layer)
}

#[test]
fn cache_entries_verify_prune_and_miss_on_tamper() {
    let (data, layer) = fixture();
    let cache = TargetCache::new(data.path(), "proj", "server-cloud", "g1");
    assert!(cache.lookup("k1").is_none());
    cache.store("k1", artifact(), &[("app.erofs", &layer)], 1, None).unwrap();
    let (entry, dir) = cache.lookup("k1").unwrap();
    assert_eq!(entry.artifact, artifact());
    assert_eq!(std::fs::read_to_string(dir.join("app.erofs")).unwrap(), "erofs bytes");
    // A different key misses.
    assert!(cache.lookup("k2").is_none());

    // Tampered bytes (a new inode, as a rewrite would be) fail verification → miss.
    std::fs::remove_file(dir.join("app.erofs")).unwrap();
    std::fs::write(dir.join("app.erofs"), "evil").unwrap();
    assert!(cache.lookup("k1").is_none());
    // A forged file name in the entry → miss.
    cache.store("k1", artifact(), &[("app.erofs", &layer)], 2, Some("hf".into())).unwrap();
    let mut forged = cache.lookup("k1").unwrap().0;
    forged.files.insert("../../escape".into(), "00".into());
    std::fs::write(cache.dir.join("k1/entry.json"), serde_json::to_vec(&forged).unwrap()).unwrap();
    assert!(cache.lookup("k1").is_none());

    // Pruning keeps the newest two entries.
    for (i, k) in ["k3", "k4", "k5"].iter().enumerate() {
        std::thread::sleep(std::time::Duration::from_millis(15));
        cache.store(k, artifact(), &[("app.erofs", &layer)], 10 + i as u64, None).unwrap();
    }
    let mut left: Vec<String> = std::fs::read_dir(&cache.dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    left.sort();
    assert_eq!(left, vec!["k4", "k5"]);
}

#[test]
fn same_generation_reuses_and_a_recreated_slug_misses_and_deletes() {
    let (data, layer) = fixture();
    let store = Store::open(&data.path().join("db.redb")).unwrap();
    let g1 = create_project(&store, "p");
    let cache = TargetCache::open(&store, data.path(), "p", "server-cloud").unwrap();
    cache.store("k", artifact(), &[("app.erofs", &layer)], 1, Some("hf".into())).unwrap();
    // A later build of the same incarnation reuses it.
    let again = TargetCache::open(&store, data.path(), "p", "server-cloud").unwrap();
    assert_eq!(again.generation, g1);
    assert!(again.lookup("k").is_some());
    assert!(again.would_have_reused("hf"));

    // Delete + re-register (another tenant) with `buildcache/p` left behind — a failed purge.
    assert!(store.delete_project("p").unwrap());
    assert!(TargetCache::open(&store, data.path(), "p", "server-cloud").is_none(), "gone → no cache");
    let g2 = create_project(&store, "p");
    assert_ne!(g1, g2);
    let theirs = TargetCache::open(&store, data.path(), "p", "server-cloud").unwrap();
    assert!(!theirs.would_have_reused("hf"), "no hint oracle on the old incarnation's source");
    assert!(theirs.lookup("k").is_none(), "byte-identical inputs still miss across incarnations");
    assert!(!theirs.dir.join("k").exists(), "the old incarnation's entry is deleted");
    // And the old build couldn't have recorded into the new incarnation either.
    let (held, lock) = DeployLockWitness::standalone();
    assert!(!cache.may_record(&store, "p", &lock));
    assert!(theirs.may_record(&store, "p", &lock));
    drop(held);
    assert!(!theirs.may_record(&store, "p", &lock), "outside the deploy lock → not recorded");
}

#[test]
fn legacy_and_aged_entries_miss_and_are_deleted() {
    let (data, layer) = fixture();
    let cache = TargetCache::new(data.path(), "p", "server-cloud", "g1");
    let rewrite = |key: &str, f: &dyn Fn(&mut CacheEntry)| {
        cache.store(key, artifact(), &[("app.erofs", &layer)], 1, None).unwrap();
        let path = cache.dir.join(key).join("entry.json");
        let mut entry: CacheEntry = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        f(&mut entry);
        std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
    };
    // A record from before generations (no `generation`, no `stored_at`), even at today's version.
    rewrite("legacy", &|e| {
        e.generation = None;
        e.stored_at = None;
    });
    assert!(cache.lookup("legacy").is_none());
    assert!(!cache.dir.join("legacy").exists());
    // An older format version.
    rewrite("v1", &|e| e.version = BUILD_KEY_VERSION - 1);
    assert!(cache.lookup("v1").is_none());
    assert!(!cache.dir.join("v1").exists());
    // Stored long ago — aged even though its mtime (bumped by reuse) is fresh.
    rewrite("old", &|e| e.stored_at = Some(unix_now() - MAX_ENTRY_AGE.as_secs() - 1));
    assert!(cache.lookup("old").is_none());
    assert!(!cache.dir.join("old").exists());
    // Stored "in the future" (clock stepped back) is aged too.
    rewrite("future", &|e| e.stored_at = Some(unix_now() + 3600));
    assert!(cache.lookup("future").is_none());
}

#[test]
fn sweep_keeps_only_current_entries() {
    let (data, layer) = fixture();
    let mine = TargetCache::new(data.path(), "p", "server-cloud", "g2");
    let old = TargetCache::new(data.path(), "p", "server-cloud", "g1");
    old.store("a", artifact(), &[("app.erofs", &layer)], 1, None).unwrap();
    mine.store("b", artifact(), &[("app.erofs", &layer)], 2, None).unwrap();
    std::fs::create_dir_all(mine.dir.join(".tmp-c-3")).unwrap(); // a store in progress
    std::fs::create_dir_all(mine.dir.join("torn")).unwrap(); // no record
    let targets = data.path().join("buildcache/p/targets");

    assert_eq!(sweep_targets(&targets, Some("g2"), unix_now()), 2);
    let mut left: Vec<String> = std::fs::read_dir(&mine.dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert_eq!(left, vec![".tmp-c-3", "b"]);
    // Aged out at rest.
    assert_eq!(sweep_targets(&targets, Some("g2"), unix_now() + MAX_ENTRY_AGE.as_secs() + 1), 1);
    // An unregistered project loses its whole targets dir.
    mine.store("b", artifact(), &[("app.erofs", &layer)], 4, None).unwrap();
    sweep_targets(&targets, None, unix_now());
    assert!(!targets.exists());
}
