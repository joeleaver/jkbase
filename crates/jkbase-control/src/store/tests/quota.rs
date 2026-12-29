use super::*;

#[test]
fn tenant_quota_and_warm_usage_roundtrip() {
    let (store, path) = tmp_db();
    // Default when no override; no override recorded yet.
    assert_eq!(
        store.get_tenant_quota("t1").unwrap().warm_vm_max,
        DEFAULT_TENANT_QUOTA.warm_vm_max
    );
    assert!(store.get_tenant_quota_override("t1").unwrap().is_none());
    // An override persists and is isolated to that tenant.
    store
        .update_tenant_quota("t1", |q| TenantQuotaLimits {
            warm_vm_max: 40,
            warm_relay_max: 500,
            ..q
        })
        .unwrap();
    assert_eq!(store.get_tenant_quota("t1").unwrap().warm_vm_max, 40);
    assert_eq!(store.get_tenant_quota("t1").unwrap().warm_relay_max, 500);
    assert!(store.get_tenant_quota_override("t1").unwrap().is_some());
    assert_eq!(
        store.get_tenant_quota("t2").unwrap().warm_vm_max,
        DEFAULT_TENANT_QUOTA.warm_vm_max
    );
    // Removing the override reverts to the default.
    assert!(store.remove_tenant_quota("t1").unwrap());
    assert_eq!(
        store.get_tenant_quota("t1").unwrap().warm_vm_max,
        DEFAULT_TENANT_QUOTA.warm_vm_max
    );

    // Warm-seconds accrue additively into the hour bucket and month-to-date.
    let hour = 1_000_000u64 / 3600 * 3600;
    for warm_seconds in [60, 30] {
        let held = UsageSample { row: "p".into(), warm_seconds, ..Default::default() };
        store.add_sample(&held, hour, warm_seconds);
    }
    assert_eq!(store.sum_month_to_date("p", hour).unwrap().warm_seconds, 90);
    let _ = std::fs::remove_file(path);
}

#[test]
fn quota_limits_back_compat_missing_new_fields() {
    // A QuotaLimits JSON that was serialized before max_objects / max_buckets
    // existed must deserialize with those fields set to the platform defaults.
    let old_json =
        r#"{"storage_bytes_max":1,"bandwidth_bytes_per_month":2,"build_seconds_per_month":3}"#;
    let q: QuotaLimits = serde_json::from_str(old_json).unwrap();
    assert_eq!(q.storage_bytes_max, 1);
    assert_eq!(q.bandwidth_bytes_per_month, 2);
    assert_eq!(q.build_seconds_per_month, 3);
    assert_eq!(
        q.max_objects, DEFAULT_MAX_OBJECTS,
        "max_objects should default"
    );
    assert_eq!(
        q.max_buckets, DEFAULT_MAX_BUCKETS,
        "max_buckets should default"
    );
}

#[test]
fn quota_default_override_and_status() {
    let (store, path) = tmp_db();
    // default when no override
    assert_eq!(
        store.get_quota("p").unwrap().storage_bytes_max,
        DEFAULT_QUOTA.storage_bytes_max
    );
    assert!(store.get_quota_override("p").unwrap().is_none());

    store
        .set_quota(
            "p",
            &QuotaLimits {
                storage_bytes_max: 123,
                bandwidth_bytes_per_month: 456,
                build_seconds_per_month: 789,
                max_objects: DEFAULT_MAX_OBJECTS,
                max_buckets: DEFAULT_MAX_BUCKETS,
                build_mem_mib: Some(8192),
                build_timeout_secs: Some(3600),
                build_vcpus: Some(8),
                mail_sent_per_day: 4000,
                mail_queued_bytes_max: 1 << 20,
                mail_received_per_day: 2000,
                slow_storage_bytes_max: 5 << 30,
                slow_read_bytes_per_month: 0,
                files_requests_per_sec: None,
                files_downloads: None,
            },
        )
        .unwrap();
    assert_eq!(store.get_quota("p").unwrap().storage_bytes_max, 123);
    assert_eq!(store.get_quota("p").unwrap().build_mem_mib, Some(8192));
    assert_eq!(store.get_quota("p").unwrap().build_timeout_secs, Some(3600));
    assert_eq!(store.get_quota("p").unwrap().build_vcpus, Some(8));
    assert_eq!(store.get_quota("p").unwrap().build_seconds_per_month, 789);
    assert_eq!(store.get_quota("p").unwrap().slow_storage_bytes_max, 5 << 30);
    assert_eq!(store.get_quota("p").unwrap().slow_read_bytes_per_month, 0);
    assert!(store.get_quota_override("p").unwrap().is_some());
    assert!(store.remove_quota("p").unwrap());
    assert_eq!(
        store.get_quota("p").unwrap().bandwidth_bytes_per_month,
        DEFAULT_QUOTA.bandwidth_bytes_per_month
    );

    // status round-trip
    assert!(store.get_quota_status("p").unwrap().is_none());
    store
        .save_quota_status(&QuotaStatus {
            project_id: "p".to_string(),
            bandwidth_blocked: true,
            blocked_reason: Some("cap".to_string()),
            blocked_at: 1,
            blocked_month: month_start_epoch(1_700_000_000),
        })
        .unwrap();
    assert!(
        store
            .get_quota_status("p")
            .unwrap()
            .unwrap()
            .bandwidth_blocked
    );
    assert!(store.remove_quota_status("p").unwrap());

    let _ = std::fs::remove_file(&path);
}

/// The stored override row, raw: what a server with different defaults would read back.
fn raw_quota_row(store: &Store, id: &str) -> serde_json::Value {
    let txn = store.db.begin_read().unwrap();
    let table = txn.open_table(QUOTAS).unwrap();
    serde_json::from_slice(table.get(id).unwrap().unwrap().value()).unwrap()
}

// An override stores only the caps moved off the default, so a later change of a default
// reaches the project. A full row froze the build cap at 200 minutes on every project with an
// override for anything else when the default went to 1000 (2026-12-14).
#[test]
fn quota_override_is_sparse_so_defaults_still_reach_it() {
    let (store, path) = tmp_db();
    let limits = QuotaLimits {
        storage_bytes_max: 5 * 1024 * 1024 * 1024,
        build_mem_mib: Some(8192),
        ..DEFAULT_QUOTA
    };
    store.set_quota("p", &limits).unwrap();
    let row = raw_quota_row(&store, "p");
    let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["build_mem_mib", "storage_bytes_max"], "only the moved caps: {row}");
    // Round trip is exact, and the project still counts as overridden.
    let back = store.get_quota("p").unwrap();
    assert_eq!(back.storage_bytes_max, limits.storage_bytes_max);
    assert_eq!(back.build_mem_mib, Some(8192));
    assert_eq!(back.build_seconds_per_month, DEFAULT_QUOTA.build_seconds_per_month);
    assert!(store.get_quota_override("p").unwrap().is_some());

    // An override equal to the default on every cap still keeps a (empty) row.
    store.set_quota("q", &DEFAULT_QUOTA).unwrap();
    assert_eq!(raw_quota_row(&store, "q"), serde_json::json!({}));
    assert!(store.get_quota_override("q").unwrap().is_some());

    // A row from a server whose defaults differ reads every missing cap as THIS server's
    // default: an empty row is the default on every field.
    let q = store.get_quota("q").unwrap();
    assert_eq!(q.storage_bytes_max, DEFAULT_QUOTA.storage_bytes_max);
    assert_eq!(q.bandwidth_bytes_per_month, DEFAULT_QUOTA.bandwidth_bytes_per_month);
    assert_eq!(q.build_seconds_per_month, DEFAULT_QUOTA.build_seconds_per_month);
    assert_eq!(q.build_vcpus, None);
    let _ = std::fs::remove_file(path);
}

// An owner's write under way while the operator grants something must not put the old row back.
#[test]
fn a_quota_change_keeps_what_another_one_set_meanwhile() {
    let (store, path) = tmp_db();
    project(&store, "p", "t");
    let db = &store;
    std::thread::scope(|s| {
        let owners = |current: &QuotaLimits| {
            s.spawn(move || {
                let grant = |q: &QuotaLimits| QuotaLimits { files_downloads: Some(4096), ..*q };
                db.update_quota("p", |_| true, grant).unwrap().unwrap();
            });
            // Time for it to commit, if it could.
            std::thread::sleep(std::time::Duration::from_millis(100));
            QuotaLimits { max_buckets: 5, ..*current }
        };
        db.update_quota("p", |_| true, owners).unwrap().unwrap();
    });
    let q = store.get_quota("p").unwrap();
    assert_eq!((q.max_buckets, q.files_downloads), (5, Some(4096)));
    let _ = std::fs::remove_file(path);
}
