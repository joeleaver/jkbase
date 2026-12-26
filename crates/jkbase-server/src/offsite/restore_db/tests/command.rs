//! What is listed, what may be asked together, and deleting a placed backup.

use super::super::super::restore::by_hand::quoted;
use super::super::cli::next;
use super::*;
use jkbase_control::store::SentObject;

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

/// The new machine ran a while: `--all` still brings back what was lost, not what it has.
#[tokio::test]
async fn all_is_of_the_lost_databases() {
    let l = lost().await;
    let lost = copies(&l.control(), PROJECT).remove(0).record.name;
    {
        let control = l.control();
        control.set_deployed_tier(PROJECT, "colocated").unwrap();
        let db = control.db_incarnation(PROJECT).unwrap().unwrap();
        let item = control
            .db_backup_item(PROJECT, &db.project_generation, &db.incarnation)
            .unwrap();
        let record = SentObject {
            name: "newer-but-empty".into(),
            version_id: "1".into(),
        };
        control
            .record_backup_copy(&item, record, now_unix())
            .unwrap();
    }
    let e = l.refused(&["--project", PROJECT, "--newest"]).await;
    assert!(e.contains("copies of 2 databases"), "{e}");
    // What it says to run, but for what `done` adds itself.
    let named = format!(" --record {lost}");
    let line = e.lines().find(|l| l.ends_with(&named)).unwrap();
    let config = l.dir.path().join("backup.toml");
    let (machine, typed) = line.split_once(" --project ").unwrap();
    assert!(
        machine.contains("jkbase-server restore-db --data-dir "),
        "{e}"
    );
    let with_config = format!(" --backup-config {}", config.display());
    assert!(machine.ends_with(&with_config), "{e}");
    // This one's copy opens only with the recovery key, which wasn't given.
    let empty = " --record newer-but-empty --recovery-key-file RECOVERY_KEY_FILE\n";
    assert!(e.contains(empty), "{e}");
    let typed: Vec<_> = ["--project"].into_iter().chain(typed.split(' ')).collect();
    l.done(&typed).await;
    l.assert_placed(PROJECT, TENANT, 1);
    l.done(&["--all"]).await;
    l.assert_placed(PROJECT, TENANT, 1);
}

/// A path is one word to the shell that the command is pasted into.
#[test]
fn a_printed_command_is_quoted() {
    assert_eq!(quoted("/var/jkbase-1/a_b.toml"), "/var/jkbase-1/a_b.toml");
    for odd in ["/a dir/b", "", "a'b", "$HOME;ls", "~/x", "a\"b\\", "*"] {
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf '%s|' {}", quoted(odd))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{odd}|"));
    }
}

/// Said before the owner deploys, while the disk can still be made large enough.
#[test]
fn a_large_databases_disk_is_named() {
    const MIB: u64 = 1024 * 1024;
    let said = |mib: &[u64]| {
        let placed: Vec<DbBackup> = mib
            .iter()
            .map(|n| DbBackup {
                backup_id: "b".into(),
                project_id: format!("p{n}"),
                tenant_id: "t".into(),
                created_at_ms: 1,
                size_bytes: n * MIB,
                object_key: "k".into(),
                manifest_summary: String::new(),
                status: BackupStatus::Complete,
                off_host: None,
                sha256: None,
                checked_at_ms: None,
                damaged_at_ms: None,
            })
            .collect();
        let mut out = Vec::new();
        next(&mut out, &placed).unwrap();
        String::from_utf8(out).unwrap()
    };
    let small = said(&[1, 409]);
    assert!(!small.contains("size ="), "{small}");
    let out = said(&[409, 410, 4096]);
    assert!(out.contains("\nBEFORE they are deployed"), "{out}");
    let sizes: Vec<_> = out.lines().filter(|l| l.contains("size =")).collect();
    assert_eq!(
        sizes,
        [
            "  size = \"2GiB\"  for p410, whose backup is of 429916160 bytes",
            "  size = \"10GiB\"  for p4096, whose backup is of 4294967296 bytes",
        ]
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
    // The catalogue may be an old one: it isn't said that there are none.
    for args in [&["--all"][..], &[]] {
        let out = l.done(args).await;
        assert!(out.starts_with("No project is known to have lost"), "{out}");
        assert!(out.contains("made after it was taken"), "{out}");
    }
    let out = l.done(&["--project", PROJECT]).await;
    assert!(out.starts_with("No copies of a database"), "{out}");
    assert!(out.contains("made after it was taken"), "{out}");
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
