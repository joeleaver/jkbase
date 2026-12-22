//! What is listed, what may be asked together, and deleting a placed backup.

use super::*;

#[tokio::test]
async fn copies_are_listed_and_change_nothing() {
    let l = lost().await;
    let was = files(&l.data());
    let out = l.done(&[]).await;
    assert!(
        out.starts_with("2 projects lost a database there are copies of:\n"),
        "{out}"
    );
    assert!(out.contains(&format!("\n  {PROJECT}\n")), "{out}");
    let copy = copies(&l.control(), PROJECT).remove(0);
    let out = l.done(&["--project", PROJECT]).await;
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(out.starts_with(&copy.record.name), "{out}");
    let size = database(PROJECT, 1).len();
    let rest = format!("1 h 0 min ago  {size} bytes, not checked, of the database it LOST\n");
    assert!(out.ends_with(&rest), "{out}");
    assert_eq!(files(&l.data()), was);

    l.done(&["--project", PROJECT, "--newest"]).await;
    let out = l.done(&["--project", PROJECT]).await;
    assert!(
        out.ends_with(&format!(", here as {}\n", backup_id(&copy))),
        "{out}"
    );
}

#[tokio::test]
async fn one_choice_at_a_time() {
    let l = lost().await;
    for args in [
        &["--newest"][..],
        &["--record", "r"],
        &["--all", "--project", "p"],
        &["--project", "p", "--newest", "--record", "r"],
        &["--project", "p", "--newest", "--accept-bad"],
        &["--project", "p", "--newest", "--discard", "b"],
        &["--all", "--accept-bad"],
        &["--all", "--discard", "b"],
        &["--discard", "b"],
    ] {
        let r = l.run(args).await;
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
    }
}

#[tokio::test]
async fn with_no_database_to_bring_back() {
    let l = old().await.lose().await;
    let none = "No project lost a database there are copies of.\n";
    assert_eq!(l.done(&["--all"]).await, none);
    assert!(l.done(&[]).await.starts_with("0 projects lost"));
    let out = l.done(&["--project", PROJECT]).await;
    assert!(out.starts_with("No copies of a database"), "{out}");
}

#[tokio::test]
async fn a_placed_backup_is_deleted_and_no_other() {
    let l = lost().await;
    l.done(&["--all"]).await;
    let id = l.assert_placed(PROJECT, TENANT, 1);
    let own = l
        .control()
        .create_db_backup_auto(PROJECT, TENANT)
        .unwrap()
        .backup_id;
    for (project, id, why) in [
        (PROJECT, own.as_str(), "taken on this machine"),
        (OTHER, &id, "has no backup"),
        (PROJECT, "../../x", "has no backup"),
    ] {
        let r = l.run(&["--project", project, "--discard", id]).await;
        assert_eq!(r.code, 1);
        assert!(r.err.contains(why), "{}", r.err);
    }
    l.control().delete_db_backup(PROJECT, &own).unwrap();
    l.assert_placed(PROJECT, TENANT, 1);
    l.done(&["--project", PROJECT, "--discard", &id]).await;
    assert_eq!(l.stored().len(), 1);
    l.assert_placed(OTHER, "tenant-other", 1);
}
