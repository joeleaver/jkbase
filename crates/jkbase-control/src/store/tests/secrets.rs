use super::*;

#[test]
fn delete_all_secrets_purges_only_the_target_project() {
    let (store, path) = tmp_db();
    store
        .set_secret("forumall", "DOMAIN", "forumall.jkbase.app")
        .unwrap();
    store.set_secret("forumall", "DATA_DIR", "/data").unwrap();
    // A slug that shares a prefix must NOT be swept (the ':' separator is exact).
    store.set_secret("forumall2", "OTHER", "keep").unwrap();
    store.set_secret("other", "X", "keep").unwrap();

    let removed = store.delete_all_secrets("forumall").unwrap();
    assert_eq!(removed, 2);
    assert!(store.list_secrets("forumall").unwrap().is_empty());
    assert_eq!(
        store.list_secrets("forumall2").unwrap().len(),
        1,
        "prefix boundary"
    );
    assert_eq!(store.list_secrets("other").unwrap().len(), 1);
    // Idempotent.
    assert_eq!(store.delete_all_secrets("forumall").unwrap(), 0);

    let _ = std::fs::remove_file(path);
}
