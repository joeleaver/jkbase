use super::*;

#[test]
fn signing_key_lazy_provision_sign_and_verify() {
    let (store, _p) = tmp_db();
    let now = 1_000_000;
    assert!(store.get_signing_state("proj").unwrap().is_none());
    // First call provisions serial 0 and returns a usable signer.
    let kp = store.ensure_signing_key("proj", now).unwrap();
    assert_eq!(kp.kid(), "proj.0");
    // Idempotent: a second call returns the SAME key (no rotation, byte-stable).
    let kp2 = store.ensure_signing_key("proj", now + 5).unwrap();
    assert_eq!(kp2.kid(), "proj.0");
    assert_eq!(kp2.public_bytes(), kp.public_bytes());
    // A token it signs verifies against the published JWKS.
    let tok = kp.sign(&auth_claims("proj", now)).unwrap();
    let jwks = store.get_jwks("proj", now).unwrap();
    assert_eq!(jwks.keys.len(), 1);
    let v = jose::verify(&tok, &jwks, &VerifyOptions::at(now + 10)).unwrap();
    assert_eq!(v.kid, "proj.0");
    assert_eq!(v.claims.sub, "end-user-1");
    // An unprovisioned project has an empty JWKS (fail-closed, verifies nothing).
    assert!(store.get_jwks("other", now).unwrap().keys.is_empty());
}

#[test]
fn signing_key_rotation_window() {
    let (store, _p) = tmp_db();
    let now = 1_000_000;
    let old = store.ensure_signing_key("proj", now).unwrap(); // proj.0
    let tok_old = old.sign(&auth_claims("proj", now)).unwrap();

    let new = store.rotate_signing_key("proj", now, false).unwrap(); // proj.1, soft
    assert_eq!(new.kid(), "proj.1");
    assert_ne!(new.public_bytes(), old.public_bytes());

    // In-window JWKS carries BOTH kids → the pre-rotation token still verifies (P0-AUTH-4).
    let jwks_in = store.get_jwks("proj", now).unwrap();
    assert_eq!(jwks_in.keys.len(), 2);
    assert!(jose::verify(&tok_old, &jwks_in, &VerifyOptions::at(now)).is_ok());

    // After the window closes the old kid is gone → the same token fails closed.
    let after = now + Store::AUTH_SIGNING_ROTATION_WINDOW_SECS + 10;
    let jwks_after = store.get_jwks("proj", after).unwrap();
    assert_eq!(jwks_after.keys.len(), 1);
    assert_eq!(jwks_after.keys[0].kid, "proj.1");
    assert_eq!(
        jose::verify(&tok_old, &jwks_after, &VerifyOptions::at(now)).unwrap_err(),
        jose::VerifyError::UnknownKid
    );

    // A HARD rotation (compromise) drops the outgoing key from JWKS immediately.
    let hard = store.rotate_signing_key("proj", now, true).unwrap(); // proj.2
    assert_eq!(hard.kid(), "proj.2");
    let jwks_hard = store.get_jwks("proj", now).unwrap();
    assert_eq!(jwks_hard.keys.len(), 1);
    assert_eq!(jwks_hard.keys[0].kid, "proj.2");
}

#[test]
fn signing_key_double_rotation_keeps_all_in_window_cohorts() {
    // Two soft rotations inside the window must NOT strand the oldest cohort (P0-AUTH-4).
    let (store, _p) = tmp_db();
    let now = 1_000_000;
    let k0 = store.ensure_signing_key("proj", now).unwrap(); // proj.0
    let tok0 = k0.sign(&auth_claims("proj", now)).unwrap();
    let k1 = store.rotate_signing_key("proj", now, false).unwrap(); // proj.1
    let tok1 = k1.sign(&auth_claims("proj", now)).unwrap();
    store.rotate_signing_key("proj", now, false).unwrap(); // proj.2

    // All three kids are published in-window → neither pre-rotation token is stranded.
    let jwks = store.get_jwks("proj", now).unwrap();
    assert_eq!(jwks.keys.len(), 3);
    assert!(jose::verify(&tok0, &jwks, &VerifyOptions::at(now)).is_ok());
    assert!(jose::verify(&tok1, &jwks, &VerifyOptions::at(now)).is_ok());

    // A HARD rotation clears the whole retiring set → both old tokens fail closed at once.
    store.rotate_signing_key("proj", now, true).unwrap(); // proj.3
    let jwks_hard = store.get_jwks("proj", now).unwrap();
    assert_eq!(jwks_hard.keys.len(), 1);
    assert_eq!(
        jose::verify(&tok0, &jwks_hard, &VerifyOptions::at(now)).unwrap_err(),
        jose::VerifyError::UnknownKid
    );
}

#[test]
fn issuer_key_create_lookup_and_owner_binding() {
    let (store, _p) = tmp_db();
    let (rec, secret) = store.create_issuer_key("proj", "tenantA", "web").unwrap();
    assert!(secret.starts_with("jkbk_"));
    assert_eq!(rec.project_id, "proj");
    assert_eq!(rec.tenant_id, "tenantA");
    // Correct secret resolves the record (O(1) fingerprint lookup); it carries the owner
    // binding the mint path re-checks (P0-AUTH-3).
    let found = store.lookup_issuer_key_by_secret(&secret).unwrap().unwrap();
    assert_eq!(found.key_id, rec.key_id);
    assert_eq!(found.tenant_id, "tenantA");
    // A wrong / unknown secret resolves to nothing (fail-closed).
    assert!(
        store
            .lookup_issuer_key_by_secret("jkbk_not-a-real-secret")
            .unwrap()
            .is_none()
    );
    // Listed, then scoped-revoked; after revoke the secret no longer resolves.
    assert_eq!(store.list_issuer_keys("proj").unwrap().len(), 1);
    assert!(store.delete_issuer_key("proj", &rec.key_id).unwrap());
    assert!(
        store
            .lookup_issuer_key_by_secret(&secret)
            .unwrap()
            .is_none()
    );
    assert_eq!(store.list_issuer_keys("proj").unwrap().len(), 0);
    // Revoking a non-existent id is a no-op false (not an error).
    assert!(!store.delete_issuer_key("proj", "JKBK00").unwrap());
}

#[test]
fn issuer_key_cap_and_teardown_purge_is_project_scoped() {
    let (store, _p) = tmp_db();
    for i in 0..Store::MAX_AUTH_ISSUER_KEYS_PER_PROJECT {
        store
            .create_issuer_key("proj", "t", &format!("k{i}"))
            .unwrap();
    }
    // Cap enforced.
    assert!(store.create_issuer_key("proj", "t", "over").is_err());
    // A second project is unaffected by the first's cap or teardown.
    let (_r, other_secret) = store.create_issuer_key("proj2", "t", "x").unwrap();

    // Teardown purges ONLY the target project's keys + signing key.
    store.ensure_signing_key("proj", 1).unwrap();
    let removed = store.delete_all_issuer_keys("proj").unwrap();
    assert_eq!(removed, Store::MAX_AUTH_ISSUER_KEYS_PER_PROJECT);
    assert_eq!(store.count_issuer_keys("proj").unwrap(), 0);
    store.delete_signing_key("proj").unwrap();
    assert!(store.get_signing_state("proj").unwrap().is_none());
    // proj2's credential still resolves.
    assert!(
        store
            .lookup_issuer_key_by_secret(&other_secret)
            .unwrap()
            .is_some()
    );
    assert_eq!(store.count_issuer_keys("proj2").unwrap(), 1);
}
