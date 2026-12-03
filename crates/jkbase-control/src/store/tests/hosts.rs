use super::*;

#[test]
fn host_crud_and_heartbeat_rmw() {
    let (store, path) = tmp_db();
    let h = HostRecord {
        host_id: "host-a".into(),
        region: "ca-east".into(),
        public_addr: Some("10.0.0.1:9090".into()),
        last_heartbeat: 0,
        cpu_template_id: None,
        kernel_id: Some("vmlinux-6.12".into()),
        capacity: HostCapacity {
            vcpus: 16,
            mem_mib: 131072,
            max_vms: 64,
        },
    };
    store.save_host(&h).unwrap();
    store
        .save_host(&HostRecord {
            host_id: "host-b".into(),
            region: "eu-west".into(),
            ..h.clone()
        })
        .unwrap();
    assert_eq!(store.list_hosts().unwrap().len(), 2);
    assert_eq!(store.get_host("host-a").unwrap().unwrap().region, "ca-east");
    assert!(store.get_host("ghost").unwrap().is_none());

    // RMW advances only last_heartbeat, preserving the rest.
    store.touch_host_heartbeat("host-a", 12345).unwrap();
    let a = store.get_host("host-a").unwrap().unwrap();
    assert_eq!(a.last_heartbeat, 12345);
    assert_eq!(a.capacity.vcpus, 16, "capacity preserved across rmw");
    assert_eq!(a.kernel_id.as_deref(), Some("vmlinux-6.12"));
    // RMW on a missing host is a silent no-op.
    store.touch_host_heartbeat("ghost", 1).unwrap();
    assert!(store.get_host("ghost").unwrap().is_none());

    assert!(store.remove_host("host-a").unwrap());
    assert!(!store.remove_host("host-a").unwrap(), "second remove false");
    assert_eq!(store.list_hosts().unwrap().len(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn host_record_back_compat_missing_optionals() {
    // A minimal host record (only the required fields) deserializes with the
    // optional/HA fields defaulted — so a record written by an earlier P0 build
    // (before later phases add fields) still loads.
    let json = r#"{"host_id":"h","region":"r"}"#;
    let h: HostRecord = serde_json::from_str(json).unwrap();
    assert_eq!(h.host_id, "h");
    assert!(h.public_addr.is_none());
    assert_eq!(h.last_heartbeat, 0);
    assert!(h.cpu_template_id.is_none());
    assert!(h.kernel_id.is_none());
    assert_eq!(h.capacity.vcpus, 0);
    assert_eq!(h.capacity.mem_mib, 0);
}
