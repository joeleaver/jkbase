//! Build-record progress: the combined log tail and the seeded VM timeout.

use super::*;

#[test]
fn log_tail_caps_at_limit() {
    let mut tail = String::new();
    append_log_tail(&mut tail, "x", &vec![b'a'; LOG_TAIL_CAP * 2]);
    assert!(tail.len() <= LOG_TAIL_CAP);
}

// The record carries the VM timeout the build runs under, so `jkbase deploy` can poll for as
// long as the build may really take (default or an admin-set long one).
#[test]
fn seeded_record_carries_the_vm_timeout() {
    use jkbase_control::store::{BuildPhase, BuildRecord, Store};
    let dir = std::env::temp_dir().join(format!(
        "jkb-seed-timeout-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("t.redb")).unwrap();
    store
        .save_build(&BuildRecord {
            project_id: "p".into(),
            build_id: 1,
            phase: BuildPhase::Building,
            targets: vec![],
            log_tail: String::new(),
            phase_timings_ms: Default::default(),
            deployed_version: None,
            error: None,
            source_commit: None,
            build_timeout_secs: None,
            notes: Vec::new(),
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
    seed_targets(&store, "p", 1, &[], Duration::from_secs(2700));
    let rec = store.get_build("p", 1).unwrap().unwrap();
    assert_eq!(rec.build_timeout_secs, Some(2700));
    let wire = serde_json::to_value(&rec).unwrap();
    assert_eq!(wire["build_timeout_secs"], 2700, "the field the CLI reads");
    let _ = std::fs::remove_dir_all(&dir);
}
