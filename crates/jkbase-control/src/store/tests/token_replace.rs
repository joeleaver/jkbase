//! Replacing an API token: which tokens work after each step.

use super::*;

/// A store with the account "t" and its tokens "laptop" and "ci".
fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("db.redb")).unwrap();
    s.create_tenant(&Tenant {
        id: "t".into(),
        email: "t@example.com".into(),
        password_hash: None,
        created_at: 1,
    })
    .unwrap();
    for name in ["laptop", "ci"] {
        s.save_api_token(&ApiToken {
            id: name.into(),
            tenant_id: "t".into(),
            name: name.into(),
            token_hash: auth::hash_token(name).unwrap(),
            created_at: 1,
        })
        .unwrap();
    }
    (s, dir)
}

fn replace(s: &Store, old_id: &str, new: &str) -> bool {
    s.replace_api_token(old_id, auth::hash_token(new).unwrap())
        .unwrap()
}

fn works(s: &Store, raw: &str) -> bool {
    s.authenticate(raw).unwrap().is_some_and(|t| t.id == "t")
}

fn rows(s: &Store) -> usize {
    let txn = s.db.begin_read().unwrap();
    txn.open_table(API_TOKENS).unwrap().iter().unwrap().count()
}

#[test]
fn the_old_token_ends_when_the_new_one_is_first_used() {
    let (s, _dir) = store();
    assert!(replace(&s, "laptop", "new"));
    // The answer may be lost or not saved yet: the old one works, however often it is used.
    assert!(works(&s, "laptop") && works(&s, "laptop"));

    assert!(works(&s, "new"));
    assert!(!works(&s, "laptop"));
    assert!(works(&s, "new"), "the new one goes on");
    assert!(works(&s, "ci"), "the account's other token is left alone");
    assert_eq!(rows(&s), 2);
}

#[test]
fn asking_again_drops_the_replacement_nobody_used() {
    let (s, _dir) = store();
    assert!(replace(&s, "laptop", "lost"));
    assert!(replace(&s, "ci", "ci-new"));
    assert!(replace(&s, "laptop", "new"));
    assert!(!works(&s, "lost"));
    assert!(works(&s, "laptop"), "a dropped replacement ends nothing");
    assert!(works(&s, "new") && !works(&s, "laptop"));
    assert!(works(&s, "ci") && works(&s, "ci-new") && !works(&s, "ci"));
    assert_eq!(rows(&s), 2);
}

#[test]
fn a_token_that_has_ended_cant_be_replaced() {
    let (s, _dir) = store();
    assert!(replace(&s, "laptop", "new"));
    assert!(works(&s, "new"));
    assert!(!replace(&s, "laptop", "another"));
    assert!(!works(&s, "another"));
    assert!(!replace(&s, "never", "another"));
}

/// A first use that read its token just before the token was dropped must not end the old one.
#[test]
fn a_dropped_replacement_doesnt_take_over() {
    let (s, _dir) = store();
    let id_of = |raw| s.authenticate_token(raw).unwrap().unwrap().1;
    assert!(!s.take_over("dropped").unwrap());
    assert!(replace(&s, "laptop", "new"));
    let id = id_of("new");
    // Two first uses at once: the second finds it done.
    assert!(s.take_over(&id).unwrap());
    assert!(works(&s, "new") && works(&s, "ci"));
}

#[test]
fn a_replacement_takes_the_name_and_can_be_replaced() {
    let (s, _dir) = store();
    assert!(replace(&s, "laptop", "second"));
    let (_, second) = s.authenticate_token("second").unwrap().unwrap();
    assert!(replace(&s, &second, "third"));
    let (_, third) = s.authenticate_token("third").unwrap().unwrap();
    assert!(!works(&s, "laptop") && !works(&s, "second"));

    let txn = s.db.begin_read().unwrap();
    let table = txn.open_table(API_TOKENS).unwrap();
    // As a server from before replacement reads the row.
    let row: ApiToken =
        serde_json::from_slice(table.get(third.as_str()).unwrap().unwrap().value()).unwrap();
    assert_eq!((row.name.as_str(), row.tenant_id.as_str()), ("laptop", "t"));
}
