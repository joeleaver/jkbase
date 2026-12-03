use super::*;

#[test]
fn access_keys_issue_lookup_and_scope_to_project() {
    let (store, path) = tmp_db();
    let a = store.create_access_key("proj-a", "tenant-a", "ci").unwrap();
    let b = store.create_access_key("proj-b", "tenant-b", "").unwrap();
    // Issued ids are unique, AKIA-shaped, and `/`-free (SigV4 Credential safe).
    assert_ne!(a.access_key_id, b.access_key_id);
    assert!(a.access_key_id.starts_with("JKBA") && !a.access_key_id.contains('/'));
    assert!(!a.secret_key.is_empty() && a.secret_key != b.secret_key);

    // O(1) reverse lookup resolves the owning project + secret.
    let got = store.lookup_access_key(&a.access_key_id).unwrap().unwrap();
    assert_eq!(got.project_id, "proj-a");
    assert_eq!(got.secret_key, a.secret_key);
    assert!(
        store
            .lookup_access_key("JKBADEADBEEF00000000")
            .unwrap()
            .is_none()
    );

    // List is per-project.
    assert_eq!(store.list_access_keys("proj-a").unwrap().len(), 1);
    assert_eq!(store.list_access_keys("proj-b").unwrap().len(), 1);

    // A tenant can't revoke another project's key by guessing the id.
    assert!(!store.delete_access_key("proj-b", &a.access_key_id).unwrap());
    assert!(store.lookup_access_key(&a.access_key_id).unwrap().is_some());
    // The owning project can.
    assert!(store.delete_access_key("proj-a", &a.access_key_id).unwrap());
    assert!(store.lookup_access_key(&a.access_key_id).unwrap().is_none());
    assert!(store.list_access_keys("proj-a").unwrap().is_empty());

    let _ = std::fs::remove_file(path);
}

#[test]
fn db_and_s3_keyspaces_never_cross_resolve() {
    let (store, path) = tmp_db();
    let s3 = store.create_access_key("proj", "t", "s3").unwrap();
    let (db, _db_secret) = store.create_db_access_key("proj", "t", "db").unwrap();

    // [R2]: an S3 key id must NOT resolve on the DB path, and a DB key id must NOT
    // resolve on the S3 path — separate tables, not a shared scope flag that's one
    // default-value bug from cross-streaming.
    assert!(
        store
            .lookup_db_access_key(&s3.access_key_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .lookup_access_key(&db.access_key_id)
            .unwrap()
            .is_none()
    );

    // Each keyspace lists only its own kind.
    assert_eq!(store.list_access_keys("proj").unwrap().len(), 1);
    assert_eq!(store.list_db_access_keys("proj").unwrap().len(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn delete_all_access_keys_purges_only_the_target_project() {
    let (store, path) = tmp_db();
    let k1 = store.create_access_key("forumall", "t1", "a").unwrap();
    let _k2 = store.create_access_key("forumall", "t1", "b").unwrap();
    // A slug that shares a prefix must NOT be swept (the ':' separator is exact).
    let keep = store.create_access_key("forumall2", "t2", "c").unwrap();

    let removed = store.delete_all_access_keys("forumall").unwrap();
    assert_eq!(removed, 2);
    assert!(store.list_access_keys("forumall").unwrap().is_empty());
    // Primary records are gone too (not just the index) — no orphaned secrets.
    assert!(
        store
            .lookup_access_key(&k1.access_key_id)
            .unwrap()
            .is_none()
    );
    // Prefix boundary: forumall2's key survives and still resolves.
    assert_eq!(
        store.list_access_keys("forumall2").unwrap().len(),
        1,
        "prefix boundary"
    );
    assert!(
        store
            .lookup_access_key(&keep.access_key_id)
            .unwrap()
            .is_some()
    );
    // Idempotent.
    assert_eq!(store.delete_all_access_keys("forumall").unwrap(), 0);

    let _ = std::fs::remove_file(path);
}

#[test]
fn binding_key_is_invisible_uncapped_rotated_and_purged() {
    let (store, path) = tmp_db();
    // Fill the project to the user-key cap; the binding key must NOT count against it.
    for i in 0..Store::MAX_ACCESS_KEYS_PER_PROJECT {
        store
            .create_access_key("p", "t1", &format!("k{i}"))
            .unwrap();
    }
    let b1 = store.mint_binding_key("p", "t1").unwrap();
    assert_eq!(b1.access_key_id, Store::binding_access_key_id("p"));
    // Resolvable by the SigV4 path…
    assert!(
        store
            .lookup_access_key(&b1.access_key_id)
            .unwrap()
            .is_some()
    );
    // …but invisible to the user key list (not in the per-project index).
    assert!(
        store
            .list_access_keys("p")
            .unwrap()
            .iter()
            .all(|k| k.access_key_id != b1.access_key_id)
    );
    assert_eq!(
        store.list_access_keys("p").unwrap().len(),
        Store::MAX_ACCESS_KEYS_PER_PROJECT
    );

    // Re-mint rotates the SECRET under the stable id (one entry, fresh secret).
    let b2 = store.mint_binding_key("p", "t1").unwrap();
    assert_eq!(b1.access_key_id, b2.access_key_id);
    assert_ne!(
        b1.secret_key, b2.secret_key,
        "deploy re-mint rotates the secret"
    );

    // Teardown purges it (by stable id) along with the user keys.
    store.delete_all_access_keys("p").unwrap();
    assert!(
        store
            .lookup_access_key(&b1.access_key_id)
            .unwrap()
            .is_none(),
        "binding key purged on teardown"
    );

    let _ = std::fs::remove_file(path);
}

#[test]
fn access_key_cap_enforced_per_project() {
    let (store, path) = tmp_db();
    // Fill up to the cap for proj-a.
    for i in 0..Store::MAX_ACCESS_KEYS_PER_PROJECT {
        store
            .create_access_key("proj-a", "t1", &format!("key-{i}"))
            .unwrap_or_else(|e| panic!("key {i} should succeed: {e}"));
    }
    assert_eq!(
        store.count_access_keys("proj-a").unwrap(),
        Store::MAX_ACCESS_KEYS_PER_PROJECT
    );
    // The next key must be rejected.
    let err = store
        .create_access_key("proj-a", "t1", "overflow")
        .unwrap_err();
    assert!(
        err.to_string().contains("access key limit reached"),
        "unexpected error: {err}"
    );
    // A different project is unaffected — it can still issue keys freely.
    store
        .create_access_key("proj-b", "t2", "first")
        .expect("proj-b should not be throttled by proj-a's cap");
    assert_eq!(store.count_access_keys("proj-b").unwrap(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn access_key_range_scan_isolates_projects() {
    let (store, path) = tmp_db();
    // proj-x and proj-x2 share a prefix; verify the range boundary is exact.
    store.create_access_key("proj-x", "t1", "a").unwrap();
    store.create_access_key("proj-x", "t1", "b").unwrap();
    store.create_access_key("proj-x2", "t2", "c").unwrap();

    // list_access_keys must see exactly this project's entries.
    assert_eq!(store.list_access_keys("proj-x").unwrap().len(), 2);
    assert_eq!(store.list_access_keys("proj-x2").unwrap().len(), 1);
    assert_eq!(store.count_access_keys("proj-x").unwrap(), 2);
    assert_eq!(store.count_access_keys("proj-x2").unwrap(), 1);

    // delete_all_access_keys must not sweep the sibling project.
    let removed = store.delete_all_access_keys("proj-x").unwrap();
    assert_eq!(removed, 2, "wrong removal count");
    assert!(store.list_access_keys("proj-x").unwrap().is_empty());
    assert_eq!(
        store.list_access_keys("proj-x2").unwrap().len(),
        1,
        "proj-x2 must not be swept by delete_all_access_keys(proj-x)"
    );

    let _ = std::fs::remove_file(path);
}
