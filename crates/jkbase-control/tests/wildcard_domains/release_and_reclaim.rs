//! What a release leaves behind: stale records, proof rotation, claims outliving their
//! project, and conditional removal that never touches another tenant's row.

use super::*;

/// Review N1: records a former owner left in DNS after releasing a VERIFIED wildcard
/// must not let them re-snipe the name from its new claimant. Releasing it rotates the
/// former owner's proof generation, so the stale records prove nothing.
#[tokio::test]
async fn stale_records_after_a_verified_release_cannot_resnipe() {
    let h = spawn("stale", dns01()).await;
    // Former holder t1 (e.g. an agency) set up *.shop.client.com; the client published
    // the records.
    let (_, a) = h.add(&h.t1, "app", "*.shop.client.com").await;
    h.publish_records(&a, "shop.client.com");
    assert_eq!(h.verify(&h.t1, "app", "*.shop.client.com").await.0, 200);
    // Relationship ends: t1's claim removed. Records left in DNS.
    assert_eq!(h.rm(&h.t1, "app", "*.shop.client.com").await.0, 204);
    // Client (t2) claims it on its own account.
    assert_eq!(h.add(&h.t2, "rival", "*.shop.client.com").await.0, 200);
    // t1 re-verifies with the SAME still-published records → refused.
    let (st, v) = h.verify(&h.t1, "app", "*.shop.client.com").await;
    assert_eq!(st, 400, "{v}");
    let row = h.store.get_domain("*.shop.client.com").unwrap().unwrap();
    assert_eq!(
        (row.tenant_id.as_str(), row.status),
        ("tenant-2", DomainStatus::Pending)
    );
    // t1 would need NEW records, which only the DNS owner can publish.
    let (st, again) = h.add(&h.t1, "app", "*.shop.client.com").await;
    assert_eq!(st, 202, "{again}");
    assert_ne!(again["verification"]["value"], a["verification"]["value"]);
    assert_ne!(
        again["acme_challenge"]["cname"],
        a["acme_challenge"]["cname"]
    );
}

/// Records rotate only when a VERIFIED claim is released: removing and re-adding an
/// unverified name keeps them (so the anti-ping-pong property holds).
#[tokio::test]
async fn records_rotate_only_after_releasing_a_verified_wildcard() {
    let h = spawn("rotate", dns01()).await;
    let host = "*.r.example.com";
    let (_, first) = h.add(&h.t1, "app", host).await;
    // Pending remove + re-add: same records.
    assert_eq!(h.rm(&h.t1, "app", host).await.0, 204);
    let (_, readd) = h.add(&h.t1, "app", host).await;
    assert_eq!(readd["verification"], first["verification"]);
    assert_eq!(readd["acme_challenge"], first["acme_challenge"]);
    // Verified, then removed: new records next time.
    h.publish_records(&readd, "r.example.com");
    assert_eq!(h.verify(&h.t1, "app", host).await.0, 200);
    assert_eq!(h.rm(&h.t1, "app", host).await.0, 204);
    let (_, after) = h.add(&h.t1, "app", host).await;
    assert_ne!(after["verification"], first["verification"]);
    assert_ne!(after["acme_challenge"], first["acme_challenge"]);
    // Other tenants' records for the name are unaffected.
    assert_eq!(h.store.claim_generation("tenant-2", host).unwrap(), 0);
}

/// Review (routing L1): a claim that outlived its project (an add racing the delete)
/// must not activate onto a same-slug project someone else recreated.
#[tokio::test]
async fn a_claim_outliving_its_project_cannot_activate_on_a_recreated_slug() {
    let h = spawn("orphan", WildcardSupport::PlainHttp).await;
    let (st, a) = h.add(&h.t1, "app", "*.orphan.example.com").await;
    assert_eq!(st, 200, "{a}");
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.orphan.example.com", "TXT", &token);
    // The project goes away underneath the pending row, and tenant-2 takes the slug.
    assert!(h.store.delete_project("app").unwrap());
    h.store
        .create_project(&Project {
            id: "app".into(),
            name: "app".into(),
            tenant_id: Some("tenant-2".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let (st, v) = h.verify(&h.t1, "app", "*.orphan.example.com").await;
    assert_eq!(st, 404, "{v}");
    assert!(!h.domain_map.read().await.contains_key("*.orphan.example.com"));
}

/// Review (TLS L5): removal is decided in the write txn — a caller whose row was taken
/// over since its ownership check removes nothing.
#[tokio::test]
async fn conditional_removal_never_deletes_another_tenants_row() {
    let h = spawn("condrm", WildcardSupport::PlainHttp).await;
    seed_active(&h, "*.condrm.example.com", DomainKind::Wildcard);
    let row = h.store.get_domain("*.condrm.example.com").unwrap().unwrap();
    let (other_tenant, other_project) = if row.tenant_id == "tenant-1" {
        ("tenant-2", "rival")
    } else {
        ("tenant-1", "app")
    };
    assert!(!h
        .store
        .remove_domain_if_owned("*.condrm.example.com", other_tenant, other_project)
        .unwrap());
    assert!(h.store.get_domain("*.condrm.example.com").unwrap().is_some());
    assert!(h
        .store
        .remove_domain_if_owned("*.condrm.example.com", &row.tenant_id, &row.project_id)
        .unwrap());
    assert!(h.store.get_domain("*.condrm.example.com").unwrap().is_none());
}
