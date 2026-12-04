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
        .set_tenant_quota(
            "t1",
            &TenantQuotaLimits {
                warm_vm_max: 40,
                warm_relay_max: 500,
            },
        )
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
    store.add_warm_usage("p", hour, 60).unwrap();
    store.add_warm_usage("p", hour, 30).unwrap();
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
            },
        )
        .unwrap();
    assert_eq!(store.get_quota("p").unwrap().storage_bytes_max, 123);
    assert_eq!(store.get_quota("p").unwrap().build_mem_mib, Some(8192));
    assert_eq!(store.get_quota("p").unwrap().build_timeout_secs, Some(3600));
    assert_eq!(store.get_quota("p").unwrap().build_vcpus, Some(8));
    assert_eq!(store.get_quota("p").unwrap().build_seconds_per_month, 789);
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
