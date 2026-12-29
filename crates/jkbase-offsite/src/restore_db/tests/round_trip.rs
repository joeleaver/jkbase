//! What a lost machine's databases come back as.

use super::*;

#[tokio::test]
async fn every_lost_database_comes_back_to_its_own_project() {
    let mut o = old().await;
    for (p, n, ago) in [(PROJECT, 1, 90_000), (PROJECT, 2, 3600), (OTHER, 1, 7200)] {
        o.copy(p, n, ago).await;
    }
    // One with a database and no copy of it.
    o.u.r.add_project("never-copied", TENANT);
    o.u.r
        .control
        .set_deployed_tier("never-copied", "colocated")
        .unwrap();
    let l = o.lose().await;
    // What restore-control says to bring back is what --all does.
    let r = l.restore_control(&["--replace"]).await;
    let lost = format!("2 projects lost a database that restore-db brings back:\n  {PROJECT}\n");
    assert!(
        r.out.contains(&lost) || r.out.contains(&format!("  {OTHER}\n  {PROJECT}\n")),
        "{}",
        r.out
    );

    let out = l.done(&["--all"]).await;
    let id = l.assert_placed(PROJECT, TENANT, 2);
    let other = l.assert_placed(OTHER, "tenant-other", 1);
    assert_eq!(l.stored().len(), 2);
    for (p, id) in [(PROJECT, &id), (OTHER, &other)] {
        assert!(
            out.contains(&format!("Project {p}: placed as backup {id}, ")),
            "{out}"
        );
        assert!(
            out.contains(&format!("\n  jkbase db restore {id} --project {p}\n")),
            "{out}"
        );
    }

    // Again: nothing to do, and nothing asked of the provider.
    let gets = l.s3.state().gets;
    let was = l.stored();
    let out = l.done(&["--all"]).await;
    assert!(
        out.contains(&format!("backup {id} is already here, whole")),
        "{out}"
    );
    assert_eq!((l.stored(), l.s3.state().gets), (was, gets));
}

/// It is what `jkbase db restore` reads, and the lost database's copies are as live as before.
#[tokio::test]
async fn the_owner_can_restore_it_and_the_copies_stay() {
    use tokio::io::AsyncReadExt;
    let l = lost().await;
    l.done(&["--project", PROJECT, "--newest"]).await;
    let id = l.assert_placed(PROJECT, TENANT, 1);
    let control = l.control();
    // The project is deployed again.
    control.set_deployed_tier(PROJECT, "colocated").unwrap();
    assert!(control.pending_retire_notes().unwrap().is_empty());
    let row = control.get_db_backup(PROJECT, &id).unwrap().unwrap();
    assert_eq!(row.status, BackupStatus::Complete);
    assert_eq!(
        row.created_at_ms,
        copies(&control, PROJECT)[0].taken_unix * 1000
    );
    let mut read = Vec::new();
    let mut f = l.backups().open_read(PROJECT, &id).await.unwrap();
    f.read_to_end(&mut read).await.unwrap();
    assert!(read == database(PROJECT, 1));
    // Nobody else's.
    assert!(control.get_db_backup(OTHER, &id).unwrap().is_none());
    control.record_db_restored(PROJECT, &id).unwrap();
    assert!(
        !control
            .get_db_backup(PROJECT, &id)
            .unwrap()
            .unwrap()
            .is_waiting()
    );
    drop(control);
    let out = l.done(&["--project", PROJECT, "--newest"]).await;
    assert!(out.contains("It was restored into the database 2"), "{out}");
}

/// `restore-control --replace` drops the rows and leaves the files: they are taken as they are.
#[tokio::test]
async fn after_the_control_store_is_restored_again_the_files_are_reused() {
    let l = lost().await;
    l.done(&["--all"]).await;
    let ids =
        [PROJECT, OTHER].map(|p| l.control().list_db_backups(p).unwrap()[0].backup_id.clone());
    l.restore_control(&["--replace"]).await;
    assert!(l.control().list_db_backups(PROJECT).unwrap().is_empty());
    let gets = l.s3.state().gets;
    l.done(&["--all"]).await;
    assert_eq!(l.s3.state().gets, gets);
    assert_eq!(l.assert_placed(PROJECT, TENANT, 1), ids[0]);
    assert_eq!(l.assert_placed(OTHER, "tenant-other", 1), ids[1]);
}

/// Also a copy older than the rows that name its file.
#[tokio::test]
async fn with_the_recovery_key() {
    let mut o = old().await;
    o.copy(PROJECT, 1, 60).await;
    let l = o.lose().await;
    let key = l.recovery_file();
    l.done(&[
        "--project",
        PROJECT,
        "--newest",
        "--recovery-key-file",
        &key,
    ])
    .await;
    l.assert_placed(PROJECT, TENANT, 1);

    let l = lost().await;
    let control = l.control();
    let host = Opener::Host(l.host_key());
    let mut newest =
        super::super::choose::newest(&control, PROJECT, true, now_unix(), &again(true)).unwrap();
    newest.picked.copy.main = None;
    let stop = Interrupt::default();
    let s3 = l.s3.client();
    let e = placer(&l, &control, &s3, &host, &stop, &|_| Ok(()))
        .place(&newest.picked)
        .await
        .unwrap_err();
    assert!(
        format!("{:#}", e.cause).contains("use the recovery key"),
        "{e:?}"
    );
    let recovery = Identity::from_file_text(&l.recovery.to_secret_string()).unwrap();
    let recovery = Opener::Recovery(recovery);
    placer(&l, &control, &s3, &recovery, &stop, &|_| Ok(()))
        .place(&newest.picked)
        .await
        .unwrap();
    drop(control);
    l.assert_placed(PROJECT, TENANT, 1);
}

/// The lost machine's own backups went with it, and the new one's never push a placed one out.
#[tokio::test]
async fn the_new_databases_nights_do_not_push_it_out() {
    let l = lost().await;
    l.done(&["--all"]).await;
    let id = l.assert_placed(PROJECT, TENANT, 1);
    let control = l.control();
    let now = now_unix() * 1000;
    // As many as the cap has room for: the placed one takes none.
    for _ in 0..Store::MAX_DB_BACKUPS_PER_PROJECT {
        let b = control.create_db_backup_auto(PROJECT, TENANT).unwrap();
        control
            .set_db_backup_status(PROJECT, &b.backup_id, BackupStatus::Complete, 1, "")
            .unwrap();
    }
    assert!(control.create_db_backup_auto(PROJECT, TENANT).is_err());
    let rows = control.list_db_backups(PROJECT).unwrap();
    assert_eq!(crate::db_retention::failures_before(&rows, None, now), None);
    let gone = crate::db_retention::to_prune(rows, now + 365 * 86_400_000, |_| true);
    assert_eq!(gone.len(), Store::MAX_DB_BACKUPS_PER_PROJECT - 14);
    assert!(gone.iter().all(|b| b.backup_id != id));
}

/// Taken by a clock that was ahead, it would else be kept, once restored, for as long.
#[tokio::test]
async fn a_date_to_come_is_not_kept() {
    let l = lost().await;
    let control = l.control();
    let (host, stop) = (Opener::Host(l.host_key()), Interrupt::default());
    let n =
        super::super::choose::newest(&control, PROJECT, true, now_unix(), &again(true)).unwrap();
    let s3 = l.s3.client();
    let mut p = placer(&l, &control, &s3, &host, &stop, &|_| Ok(()));
    p.now = n.picked.copy.taken_unix - 1000;
    let row = p.place(&n.picked).await.unwrap().row;
    assert_eq!(row.created_at_ms, p.now * 1000);
}
