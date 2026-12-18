use super::*;
use jkbase_common::config::SlowSet;

#[test]
fn slow_set_round_trips_and_empty_removes_the_row() {
    let (store, _p) = tmp_db();
    assert!(store.project_slow_set("p").unwrap().is_empty());
    let mut t = std::collections::BTreeMap::new();
    t.insert("pw-assets".to_string(), vec!["raw/".to_string()]);
    let set = SlowSet::new(t).unwrap();
    store.set_project_slow_set("p", &set).unwrap();
    assert_eq!(store.project_slow_set("p").unwrap(), set);
    assert!(
        store.project_slow_set("other").unwrap().is_empty(),
        "per project"
    );
    store
        .set_project_slow_set("p", &SlowSet::default())
        .unwrap();
    assert!(store.project_slow_set("p").unwrap().is_empty());
    store.set_project_slow_set("p", &set).unwrap();
    assert!(store.delete_project_slow_set("p").unwrap());
    assert!(!store.delete_project_slow_set("p").unwrap());
    assert!(store.project_slow_set("p").unwrap().is_empty());
}

#[test]
fn slow_reads_meter_into_the_hour_and_month() {
    let (store, _p) = tmp_db();
    let now = 1_700_000_000;
    let month_start = month_start_epoch(now);
    store.add_slow_read_usage("p", now, 100).unwrap();
    store.add_slow_read_usage("p", now + 1, 20).unwrap();
    store.add_slow_read_usage("p", now + 3600, 3).unwrap();
    store.add_slow_read_usage("other", now, 999).unwrap();
    store
        .add_slow_read_usage("p", month_start - 1, 5000)
        .unwrap();
    assert_eq!(
        store
            .sum_month_to_date("p", month_start)
            .unwrap()
            .slow_read_bytes,
        123
    );
    let hour = (now / 3600) * 3600;
    let rows = store.list_usage_for_project("p", hour, hour).unwrap();
    assert_eq!(rows[0].slow_read_bytes, 120);
    // Buckets from before the field existed still decode, as zero.
    let old: UsageBucket = serde_json::from_str(r#"{"project_id":"p","hour_epoch":0,"cpu_jiffies":0,"rx_bytes":0,"tx_bytes":0,"storage_byte_seconds":0,"storage_bytes_last":0,"sample_count":0}"#).unwrap();
    assert_eq!(old.slow_read_bytes, 0);
}
