use super::*;

#[test]
fn schedules_scoped_per_project_with_last_run_rmw() {
    let (store, path) = tmp_db();
    let rec = |p: &str, f: &str| ScheduleRecord {
        project_id: p.to_string(),
        function: f.to_string(),
        cron: "*/5 * * * *".to_string(),
        last_run: None,
    };
    store.save_schedule(&rec("a", "f1")).unwrap();
    store.save_schedule(&rec("a", "f2")).unwrap();
    store.save_schedule(&rec("b", "f1")).unwrap();

    let mut a: Vec<_> = store
        .list_schedules_for_project("a")
        .unwrap()
        .into_iter()
        .map(|s| s.function)
        .collect();
    a.sort();
    assert_eq!(a, vec!["f1", "f2"], "prefix-scoped to project a");
    assert_eq!(store.list_schedules().unwrap().len(), 3, "all projects");

    store.update_schedule_last_run("a", "f1", 123).unwrap();
    let f1 = store
        .list_schedules_for_project("a")
        .unwrap()
        .into_iter()
        .find(|s| s.function == "f1")
        .unwrap();
    assert_eq!(f1.last_run, Some(123), "last_run advanced");
    assert_eq!(f1.cron, "*/5 * * * *", "cron preserved across rmw");

    // RMW on a missing schedule is a silent no-op.
    store.update_schedule_last_run("a", "ghost", 1).unwrap();

    assert!(store.remove_schedule("a", "f1").unwrap());
    assert!(
        !store.remove_schedule("a", "f1").unwrap(),
        "second remove false"
    );
    assert_eq!(store.list_schedules_for_project("a").unwrap().len(), 1);
    assert_eq!(
        store.list_schedules_for_project("b").unwrap().len(),
        1,
        "b intact"
    );

    let _ = std::fs::remove_file(&path);
}
