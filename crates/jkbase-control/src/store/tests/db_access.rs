use super::*;

#[test]
fn db_access_keys_mint_lookup_verify_and_scope() {
    let (store, path) = tmp_db();
    let (a, a_secret) = store
        .create_db_access_key("proj-a", "tenant-a", "ci")
        .unwrap();
    let (b, b_secret) = store
        .create_db_access_key("proj-b", "tenant-b", "")
        .unwrap();
    // Distinct JKBD-prefixed akids; the 240-bit secrets are unique and jkbd_-tagged.
    assert_ne!(a.access_key_id, b.access_key_id);
    assert!(a.access_key_id.starts_with("JKBD"));
    assert!(a_secret.starts_with("jkbd_") && a_secret != b_secret);

    // The record persists ONLY a fingerprint — never the secret ([R4]).
    assert_eq!(a.token_fingerprint, auth::token_fingerprint(&a_secret));
    assert_ne!(a.token_fingerprint, a_secret);

    // O(1) lookup resolves the owner; verify_secret is a const-time fingerprint match.
    let got = store
        .lookup_db_access_key(&a.access_key_id)
        .unwrap()
        .unwrap();
    assert_eq!(got.project_id, "proj-a");
    assert_eq!(got.tenant_id, "tenant-a");
    assert!(got.verify_secret(&a_secret));
    assert!(!got.verify_secret(&b_secret));
    assert!(!got.verify_secret("jkbd_wrong"));
    assert!(
        store
            .lookup_db_access_key("JKBDDEADBEEF00000000")
            .unwrap()
            .is_none()
    );

    // List + revoke are per-project (a tenant can't revoke another project's key).
    assert_eq!(store.list_db_access_keys("proj-a").unwrap().len(), 1);
    assert!(
        !store
            .delete_db_access_key("proj-b", &a.access_key_id)
            .unwrap()
    );
    assert!(
        store
            .lookup_db_access_key(&a.access_key_id)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .delete_db_access_key("proj-a", &a.access_key_id)
            .unwrap()
    );
    assert!(
        store
            .lookup_db_access_key(&a.access_key_id)
            .unwrap()
            .is_none()
    );
    assert!(store.list_db_access_keys("proj-a").unwrap().is_empty());

    let _ = std::fs::remove_file(path);
}

#[test]
fn db_access_key_cap_enforced_per_project() {
    let (store, path) = tmp_db();
    for i in 0..Store::MAX_DB_ACCESS_KEYS_PER_PROJECT {
        store
            .create_db_access_key("proj-a", "t1", &format!("k{i}"))
            .unwrap();
    }
    assert!(
        store
            .create_db_access_key("proj-a", "t1", "overflow")
            .is_err()
    );
    assert_eq!(
        store.count_db_access_keys("proj-a").unwrap(),
        Store::MAX_DB_ACCESS_KEYS_PER_PROJECT
    );
    // A different project is unaffected by another's full cap.
    assert!(store.create_db_access_key("proj-b", "t2", "ok").is_ok());

    let _ = std::fs::remove_file(path);
}

#[test]
fn db_splice_secret_set_get_overwrite_delete() {
    let (store, path) = tmp_db();
    assert_eq!(store.get_db_splice_secret("p").unwrap(), None);
    store.set_db_splice_secret("p", "s3cr3t-1").unwrap();
    assert_eq!(
        store.get_db_splice_secret("p").unwrap().as_deref(),
        Some("s3cr3t-1")
    );
    // Overwrite (a fresh secret each deploy).
    store.set_db_splice_secret("p", "s3cr3t-2").unwrap();
    assert_eq!(
        store.get_db_splice_secret("p").unwrap().as_deref(),
        Some("s3cr3t-2")
    );
    // Scoped to the project.
    assert_eq!(store.get_db_splice_secret("q").unwrap(), None);
    store.delete_db_splice_secret("p").unwrap();
    assert_eq!(store.get_db_splice_secret("p").unwrap(), None);
    let _ = std::fs::remove_file(path);
}

#[test]
fn db_admin_token_mint_get_overwrite_delete_and_scope() {
    let (store, path) = tmp_db();
    assert_eq!(store.get_db_admin_token("p").unwrap(), None);
    let t1 = store.mint_db_admin_token("p").unwrap();
    assert!(t1.starts_with("jkba_"));
    assert_eq!(
        store.get_db_admin_token("p").unwrap().as_deref(),
        Some(t1.as_str())
    );
    // Rotates on each deploy (fresh value).
    let t2 = store.mint_db_admin_token("p").unwrap();
    assert_ne!(t1, t2);
    assert_eq!(
        store.get_db_admin_token("p").unwrap().as_deref(),
        Some(t2.as_str())
    );
    // Scoped to the project; purged on teardown.
    assert_eq!(store.get_db_admin_token("q").unwrap(), None);
    store.delete_db_admin_token("p").unwrap();
    assert_eq!(store.get_db_admin_token("p").unwrap(), None);
    let _ = std::fs::remove_file(path);
}

#[test]
fn delete_all_db_access_keys_purges_only_the_target_project() {
    let (store, path) = tmp_db();
    let (k1, _) = store.create_db_access_key("forumall", "t1", "a").unwrap();
    let _ = store.create_db_access_key("forumall", "t1", "b").unwrap();
    // Prefix boundary: a same-prefix slug must NOT be swept (':' separator is exact).
    let keep = store
        .create_db_access_key("forumall2", "t2", "c")
        .unwrap()
        .0;

    let removed = store.delete_all_db_access_keys("forumall").unwrap();
    assert_eq!(removed, 2);
    assert!(
        store
            .lookup_db_access_key(&k1.access_key_id)
            .unwrap()
            .is_none()
    );
    assert!(store.list_db_access_keys("forumall").unwrap().is_empty());
    assert!(
        store
            .lookup_db_access_key(&keep.access_key_id)
            .unwrap()
            .is_some(),
        "prefix boundary: forumall2 must survive"
    );
    // Idempotent.
    assert_eq!(store.delete_all_db_access_keys("forumall").unwrap(), 0);

    let _ = std::fs::remove_file(path);
}
