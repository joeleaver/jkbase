use super::*;

#[test]
fn vm_allocation_new_fields_back_compat() {
    // An allocation persisted before host_id/placement_epoch existed must
    // deserialize with those fields defaulted (empty host, epoch 0).
    let old = r#"{"project_id":"p","ip":"172.16.0.2","tap_device":"jktap-p","mac":"AA:BB:CC:00:00:02"}"#;
    let a: VmAllocation = serde_json::from_str(old).unwrap();
    assert_eq!(a.project_id, "p");
    assert_eq!(a.host_id, "", "host_id defaults empty");
    assert_eq!(a.placement_epoch, 0, "placement_epoch defaults 0");
    // New values round-trip through JSON.
    let mut a2 = a.clone();
    a2.host_id = "host-a".into();
    a2.placement_epoch = 7;
    let back: VmAllocation =
        serde_json::from_str(&serde_json::to_string(&a2).unwrap()).unwrap();
    assert_eq!(back.host_id, "host-a");
    assert_eq!(back.placement_epoch, 7);
}
