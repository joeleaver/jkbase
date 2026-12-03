use super::*;

#[test]
fn provenance_fields_are_backward_compatible() {
    // Records written before B2 deserialize with the new fields defaulted.
    let dm: DeploymentMeta =
        serde_json::from_str(r#"{"project_id":"p","version":3,"created_at":7}"#).unwrap();
    assert!(dm.layer_digests.is_empty());

    let ts: BuildTargetStatus =
        serde_json::from_str(r#"{"name":"web","kind":"server","phase":"succeeded"}"#).unwrap();
    assert!(ts.builder_digest.is_none());
    assert!(ts.cache_key.is_none());
    assert!(ts.source_commit.is_none());
    assert!(ts.duration_breakdown_ms.is_empty());
    assert!(!ts.cache_hit);

    let br: BuildRecord = serde_json::from_str(
        r#"{"project_id":"p","build_id":1,"phase":"queued","created_at":0,"updated_at":0}"#,
    )
    .unwrap();
    assert!(br.source_commit.is_none());

    // New values round-trip through JSON.
    let mut ts2 = ts.clone();
    ts2.builder_digest = Some("sha256:abc".into());
    ts2.duration_breakdown_ms.insert("compile".into(), 1200);
    let back: BuildTargetStatus =
        serde_json::from_str(&serde_json::to_string(&ts2).unwrap()).unwrap();
    assert_eq!(back.builder_digest.as_deref(), Some("sha256:abc"));
    assert_eq!(back.duration_breakdown_ms.get("compile"), Some(&1200));
}

#[test]
fn deployments_listed_newest_first_and_scoped_per_project() {
    let (store, path) = tmp_db();
    store.save_deployment(&meta("a", 1)).unwrap();
    store.save_deployment(&meta("a", 2)).unwrap();
    store.save_deployment(&meta("a", 10)).unwrap();
    store.save_deployment(&meta("b", 5)).unwrap();

    let a = store.list_deployments("a").unwrap();
    assert_eq!(
        a.iter().map(|d| d.version).collect::<Vec<_>>(),
        vec![10, 2, 1],
        "newest version first"
    );
    let b = store.list_deployments("b").unwrap();
    assert_eq!(b.len(), 1, "other project's deployments excluded");
    assert_eq!(b[0].version, 5);

    assert_eq!(store.get_deployment("a", 2).unwrap().unwrap().version, 2);
    assert!(store.get_deployment("a", 99).unwrap().is_none());

    assert!(store.remove_deployment("a", 2).unwrap());
    assert_eq!(
        store
            .list_deployments("a")
            .unwrap()
            .iter()
            .map(|d| d.version)
            .collect::<Vec<_>>(),
        vec![10, 1]
    );

    let _ = std::fs::remove_file(&path);
}
