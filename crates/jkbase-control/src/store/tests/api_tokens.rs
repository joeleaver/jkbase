//! API tokens by fingerprint: new ones at once, old ones from their next use, and going back to a
//! server from before fingerprints and forward again.

use super::*;
use crate::auth::NewApiToken;
use crate::store::token_replace::TokenRow;
use std::path::Path;

fn open(dir: &Path) -> Store {
    Store::open(&dir.join("db.redb")).unwrap()
}

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    for id in ["t", "u"] {
        s.create_tenant(&Tenant {
            id: id.into(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    }
    (s, dir)
}

/// A token as a server from before fingerprints made it; its id is `raw` too.
fn old_row(raw: &str, tenant: &str) -> ApiToken {
    ApiToken {
        id: raw.into(),
        tenant_id: tenant.into(),
        name: "old".into(),
        token_hash: auth::hash_token(raw).unwrap(),
        created_at: 1,
    }
}

fn add_new(s: &Store, tenant: &str) -> NewApiToken {
    let new = NewApiToken::make(tenant, "new").unwrap();
    s.add_api_token(&new).unwrap();
    new
}

fn whose(found: Result<Option<(Tenant, String)>>) -> Option<(String, String)> {
    found.unwrap().map(|(t, id)| (t.id, id))
}

fn pair(tenant: &str, id: &str) -> Option<(String, String)> {
    Some((tenant.into(), id.into()))
}

/// Fingerprint → id.
fn index(s: &Store) -> Vec<(String, String)> {
    s.tokens.by_fingerprint()
}

/// The sign-in of the server before fingerprints, word for word but for its error type.
fn before_fingerprints(s: &Store, raw_token: &str) -> Option<(String, String)> {
    #[derive(Deserialize)]
    struct Row {
        #[serde(flatten)]
        token: ApiToken,
        #[serde(default)]
        replaces: Option<String>,
    }
    let txn = s.db.begin_read().unwrap();
    let tokens = txn.open_table(API_TOKENS).unwrap();
    let tenants = txn.open_table(TENANTS).unwrap();
    for entry in tokens.iter().unwrap() {
        let (_key, value) = entry.unwrap();
        let row: Row = serde_json::from_slice(value.value()).unwrap();
        if auth::verify_token(raw_token, &row.token.token_hash)
            && let Some(tenant) = tenants.get(row.token.tenant_id.as_str()).unwrap()
        {
            let tenant: Tenant = serde_json::from_slice(tenant.value()).unwrap();
            assert_eq!(row.replaces, None);
            return Some((tenant.id, row.token.id));
        }
    }
    None
}

#[test]
fn a_token_is_256_random_bits() {
    let (a, b) = (auth::generate_token(), auth::generate_token());
    assert_ne!(a, b);
    let bits = a.strip_prefix("jkb_").unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(bits);
    assert_eq!(bytes.unwrap().len(), 32);
}

#[test]
fn new_tokens_are_found_by_fingerprint_from_the_start() {
    let (s, _dir) = store();
    let new = add_new(&s, "t");
    assert_eq!(whose(s.find_api_token(&new.raw)), pair("t", &new.token.id));

    let account = Tenant {
        id: "v".into(),
        email: "v@example.com".into(),
        password_hash: None,
        created_at: 1,
    };
    let first = NewApiToken::make("v", "default").unwrap();
    s.sign_up(&account, &first, None).unwrap();
    assert_eq!(
        whose(s.find_api_token(&first.raw)),
        pair("v", &first.token.id)
    );

    assert!(s.replace_api_token(&first.token.id, "next").unwrap());
    assert!(whose(s.find_api_token("next")).is_some());
    assert_eq!(whose(s.find_api_token(&first.raw)), None);

    assert!(!s.has_old_tokens(), "nobody comes to the old check");
    assert_eq!(whose(s.find_api_token("made-up")), None);
}

#[test]
fn an_old_token_is_found_by_fingerprint_after_its_next_use() {
    let (s, dir) = store();
    for (raw, tenant) in [("a", "t"), ("b", "u")] {
        s.save_api_token(&old_row(raw, tenant)).unwrap();
    }
    drop(s);
    let s = open(dir.path());
    assert_eq!(s.tokens.count_old(), 2);
    assert_eq!(whose(s.find_api_token("b")), None);
    assert_eq!(whose(s.authenticate_old_token("made-up")), None);
    assert_eq!(s.tokens.count_old(), 2);

    assert_eq!(whose(s.authenticate_old_token("b")), pair("u", "b"));
    assert_eq!(whose(s.find_api_token("b")), pair("u", "b"));
    assert_eq!(s.tokens.count_old(), 1, "only the other is still checked");
    drop(s);
    let s = open(dir.path());
    assert_eq!(s.tokens.count_old(), 1);
    assert_eq!(whose(s.find_api_token("b")), pair("u", "b"));
    assert_eq!(whose(s.authenticate_old_token("a")), pair("t", "a"));
    assert!(!s.has_old_tokens());
}

/// The server before fingerprints takes every token this one made or used.
#[test]
fn going_back_keeps_every_token_working() {
    let (s, _dir) = store();
    s.save_api_token(&old_row("old", "t")).unwrap();
    s.save_api_token(&old_row("unused", "u")).unwrap();
    assert!(whose(s.authenticate_old_token("old")).is_some());
    let new = add_new(&s, "u");
    assert!(s.replace_api_token("old", "replaced").unwrap());
    let (_, replaced) = whose(s.find_api_token("replaced")).unwrap();

    assert_eq!(before_fingerprints(&s, &new.raw), pair("u", &new.token.id));
    assert_eq!(before_fingerprints(&s, "replaced"), pair("t", &replaced));
    assert_eq!(before_fingerprints(&s, "unused"), pair("u", "unused"));
    assert_eq!(before_fingerprints(&s, "old"), None);
}

/// What an older server did to the rows alone, put right when this one opens the store again.
#[test]
fn coming_forward_again_goes_by_the_rows() {
    let (s, dir) = store();
    let (ended, kept) = (add_new(&s, "t"), add_new(&s, "t"));
    let written_again = add_new(&s, "u");
    let txn = s.db.begin_write().unwrap();
    {
        let mut rows = txn.open_table(API_TOKENS).unwrap();
        rows.remove(ended.token.id.as_str()).unwrap();
        // Waiting to replace `kept`.
        let row = TokenRow {
            token: old_row("made-there", "t"),
            replaces: Some(kept.token.id.clone()),
            fingerprint: None,
        };
        let row = serde_json::to_vec(&row).unwrap();
        rows.insert("made-there", row.as_slice()).unwrap();
        // As its first use there writes a replacement: without the key that server doesn't know.
        let row = serde_json::to_vec(&written_again.token).unwrap();
        rows.insert(written_again.token.id.as_str(), row.as_slice())
            .unwrap();
    }
    txn.commit().unwrap();
    // Even before the open: the fingerprint leads to no row.
    assert_eq!(whose(s.find_api_token(&ended.raw)), None);
    drop(s);

    let s = open(dir.path());
    assert_eq!(index(&s), [(kept.fingerprint(), kept.token.id.clone())]);
    assert_eq!(
        whose(s.find_api_token(&kept.raw)),
        pair("t", &kept.token.id)
    );
    let again = pair("u", &written_again.token.id);
    assert_eq!(whose(s.authenticate_old_token(&written_again.raw)), again);
    assert_eq!(whose(s.find_api_token(&written_again.raw)), again);
    let made = whose(s.authenticate_old_token("made-there"));
    assert_eq!(made, pair("t", "made-there"));
    assert_eq!(whose(s.find_api_token(&kept.raw)), None, "replaced");
    assert_eq!(
        whose(s.find_api_token("made-there")),
        pair("t", "made-there")
    );
    assert!(!s.has_old_tokens());
    assert_eq!(index(&s).len(), 2);
}

#[test]
fn an_ended_token_leaves_nothing_behind() {
    let (s, _dir) = store();
    s.save_api_token(&old_row("old", "t")).unwrap();
    assert!(s.replace_api_token("old", "lost").unwrap());
    assert!(s.replace_api_token("old", "new").unwrap());
    assert_eq!(whose(s.find_api_token("lost")), None);
    assert_eq!(
        index(&s).len(),
        1,
        "the dropped replacement's is gone"
    );
    assert!(whose(s.find_api_token("new")).is_some());
    // Never used since fingerprints, and ended.
    assert!(!s.has_old_tokens());
    assert_eq!(whose(s.authenticate_old_token("old")), None);
    let (_, id) = whose(s.find_api_token("new")).unwrap();
    assert_eq!(index(&s), [(auth::token_fingerprint("new"), id)]);
}

/// An old token's check takes a while, in which the token may end: its use then goes by what it is
/// by the end, and doesn't bring it back.
#[test]
fn an_old_token_that_ends_during_its_check_is_refused() {
    let (s, _dir) = store();
    s.save_api_token(&old_row("old", "t")).unwrap();
    assert!(s.replace_api_token("old", "new").unwrap());
    assert!(whose(s.find_api_token("new")).is_some());
    let fingerprint = auth::token_fingerprint("old");
    let late = s.first_use("old", Some(&fingerprint)).unwrap();
    assert!(late.is_none());
    assert_eq!(whose(s.find_api_token("old")), None);
    assert_eq!(index(&s).len(), 1);
}

#[test]
fn tokens_of_an_account_that_is_gone_dont_work() {
    let (s, _dir) = store();
    let new = add_new(&s, "u");
    s.save_api_token(&old_row("old", "u")).unwrap();
    assert!(s.replace_api_token(&new.token.id, "next").unwrap());
    let txn = s.db.begin_write().unwrap();
    txn.open_table(TENANTS).unwrap().remove("u").unwrap();
    txn.commit().unwrap();
    for raw in [new.raw.as_str(), "next", "old"] {
        assert_eq!(whose(s.find_api_token(raw)), None, "{raw}");
        assert_eq!(whose(s.authenticate_old_token(raw)), None, "{raw}");
    }
    assert_eq!(index(&s).len(), 2, "the old one was not indexed");
}

/// Uses at once, while others end tokens: a token that works is never refused.
#[test]
fn uses_at_once_never_miss_a_token_being_indexed() {
    let (s, _dir) = store();
    for raw in ["a", "b", "c"] {
        s.save_api_token(&old_row(raw, "t")).unwrap();
    }
    std::thread::scope(|scope| {
        for i in 0..9 {
            let (s, raw) = (&s, ["a", "b", "c"][i % 3]);
            scope.spawn(move || {
                // As a request does.
                let old = s.has_old_tokens();
                let found = match whose(s.find_api_token(raw)) {
                    None if old => whose(s.authenticate_old_token(raw)),
                    found => found,
                };
                assert_eq!(found, pair("t", raw));
            });
        }
    });
    assert!(!s.has_old_tokens());
    assert_eq!(index(&s).len(), 3);
}
