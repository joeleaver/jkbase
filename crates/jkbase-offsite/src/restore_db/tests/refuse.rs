//! What is refused, having changed nothing.

use super::super::super::restore::room::SPARE_BYTES;
use super::super::choose::newest;
use super::*;
use jkbase_backup::names::OBJECTS;

/// Register `id` anew, for `tenant`, as after a delete.
fn register_again(l: &New, id: &str, tenant: &str) {
    let control = l.control();
    let mut p = control.get_project(id).unwrap().unwrap();
    control.delete_project(id).unwrap();
    p.tenant_id = Some(tenant.into());
    p.generation = None;
    control.create_project(&p).unwrap();
}

/// A freed name can be anyone's: a deleted project's database goes only to the same owner, only
/// when asked for, and only with the recovery key.
#[tokio::test]
async fn another_projects_database() {
    for tenant in ["tenant-new", TENANT] {
        let l = lost().await;
        let record = copies(&l.control(), PROJECT)[0].record.name.clone();
        register_again(&l, PROJECT, tenant);
        let e = l.refused(&["--project", PROJECT, "--newest"]).await;
        assert!(e.contains("no copy of a database"), "{e}");
        let out = l.done(&["--all"]).await;
        assert!(!out.contains(&format!("Project {PROJECT}:")), "{out}");
        let out = l.done(&["--project", PROJECT]).await;
        let whose = if tenant == TENANT {
            "of a deleted project of this name (needs the recovery key)\n"
        } else {
            "of a deleted project of this name, of another owner: always refused\n"
        };
        assert!(out.ends_with(whose), "{out}");
        let named = ["--project", PROJECT, "--record", &record];
        let e = l.refused(&named).await;
        let why = if tenant == TENANT {
            "only the recovery key opens it"
        } else {
            "of another owner"
        };
        assert!(e.contains(why), "{e}");
        let key = l.recovery_file();
        let with_key = [&named[..], &["--recovery-key-file", &key]].concat();
        if tenant == TENANT {
            l.done(&with_key).await;
            l.assert_placed(PROJECT, TENANT, 1);
        } else {
            let e = l.refused(&with_key).await;
            assert!(e.contains("of another owner"), "{e}");
        }
        // By its record, but for a project it isn't of.
        let e = l.refused(&["--project", OTHER, "--record", &record]).await;
        assert!(e.contains("has no database copy"), "{e}");
    }
}

#[tokio::test]
async fn a_copy_found_bad() {
    let mut o = old().await;
    o.copy(PROJECT, 1, 7200).await;
    let bad = o.copy(PROJECT, 2, 3600).await;
    let verdict = |o: &Old, c: &BackupCopy| {
        let (name, version) = (&c.record.name, &c.record.version_id);
        o.u.r
            .control
            .record_copy_verdict(name, version, false, now_unix())
            .unwrap()
    };
    verdict(&o, &bad);
    let l = o.lose().await;
    let named = ["--project", PROJECT, "--record", &bad.record.name];
    let e = l.refused(&named).await;
    assert!(e.contains("found BAD") && e.contains("--accept-bad"), "{e}");
    let out = l.done(&["--project", PROJECT, "--newest"]).await;
    let passed = format!(
        "NOT the newest: 1 newer passed over:\n    {}  found BAD\n",
        bad.record.name
    );
    assert!(out.contains(&passed), "{out}");
    l.assert_placed(PROJECT, TENANT, 1);
    // Whole all the same, which is checked.
    let out = l.done(&[&named[..], &["--accept-bad"]].concat()).await;
    assert!(out.contains("(checked BAD)"), "{out}");
    assert_eq!(l.stored().len(), 2);
}

#[tokio::test]
async fn a_copy_gone_or_damaged_at_the_provider() {
    let l = lost().await;
    let name = {
        let control = l.control();
        let main = copies(&control, PROJECT)[0].main.clone().unwrap();
        format!("{OBJECTS}{}", main.file_id)
    };
    let good = l.s3.state().objects[&name].clone();
    if let Some(d) = &mut l.s3.state().only_version(&name).data {
        let half = d.len() / 2;
        d[half] ^= 1;
    }
    let args = ["--project", PROJECT, "--newest"];
    let e = l.refused(&args).await;
    assert!(e.contains("the copy's backup: damaged"), "{e}");
    l.s3.state().objects.remove(&name);
    let e = l.refused(&args).await;
    assert!(e.contains("gone from the backup bucket"), "{e}");
    assert!(e.starts_with("\nNo backup was placed for project "), "{e}");

    // The others are brought back all the same, and it says which isn't.
    let r = l.run(&["--all"]).await;
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains(&format!("for 1 of 2 projects: {PROJECT}.")),
        "{}",
        r.err
    );
    l.assert_placed(OTHER, "tenant-other", 1);
    assert_eq!(l.stored().len(), 1);
    l.s3.state().objects.insert(name, good);
    l.done(&["--all"]).await;
    l.assert_placed(PROJECT, TENANT, 1);
}

/// Nothing that has the backup's name is overwritten or taken for it.
#[tokio::test]
async fn something_else_in_its_place() {
    let l = lost().await;
    let id = backup_id(&copies(&l.control(), PROJECT)[0]);
    let file = l.backups().committed_path(PROJECT, &id).unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let args = ["--project", PROJECT, "--newest"];
    let mut near = database(PROJECT, 1);
    near[5] ^= 1;
    let elsewhere = l.dir.path().join("elsewhere");
    std::fs::write(&elsewhere, database(PROJECT, 1)).unwrap();
    for (link, bytes) in [(false, &b"x"[..]), (false, &near), (true, &[])] {
        if link {
            std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        } else {
            std::fs::write(&file, bytes).unwrap();
        }
        let r = l.run(&args).await;
        assert_eq!(r.code, 1);
        assert!(r.err.contains("is there and is not this copy"), "{}", r.err);
        assert!(l.control().list_db_backups(PROJECT).unwrap().is_empty());
        if !link {
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
        std::fs::remove_file(&file).unwrap();
    }
    // One that comes there meanwhile.
    let control = l.control();
    let (host, stop) = (Opener::Host(l.host_key()), Interrupt::default());
    let n = newest(&control, PROJECT, true, now_unix(), &again(true)).unwrap();
    let meanwhile = |s| {
        if s == Step::Noted {
            std::fs::write(&file, b"new")?;
        }
        Ok(())
    };
    let s3 = l.s3.client();
    let p = placer(&l, &control, &s3, &host, &stop, &meanwhile);
    p.place(&n.picked).await.unwrap_err();
    assert_eq!(std::fs::read(&file).unwrap(), b"new");
    assert!(control.list_db_backups(PROJECT).unwrap().is_empty());
}

#[tokio::test]
async fn no_room_or_too_large() {
    let l = lost().await;
    let control = l.control();
    let (host, stop) = (Opener::Host(l.host_key()), Interrupt::default());
    let mut n = newest(&control, PROJECT, true, now_unix(), &again(true)).unwrap();
    let gets = l.s3.state().gets;
    let full = |_: &Path| {
        Ok(Free {
            bytes: SPARE_BYTES,
            files: None,
            block: 4096,
        })
    };
    let s3 = l.s3.client();
    let mut p = placer(&l, &control, &s3, &host, &stop, &|_| Ok(()));
    p.disk = &full;
    let e = p.place(&n.picked).await.unwrap_err();
    assert!(format!("{:#}", e.cause).contains("bytes free"), "{e:?}");
    p.disk = &Free::at;
    n.picked.copy.main.as_mut().unwrap().data_size =
        crate::db_backup_store::MAX_DB_BACKUP_BYTES + 1;
    let e = p.place(&n.picked).await.unwrap_err();
    assert!(
        format!("{:#}", e.cause).contains("no database backup is larger"),
        "{e:?}"
    );
    assert_eq!(l.s3.state().gets, gets);
    drop(control);
    assert!(l.stored().is_empty() && !l.staging().exists());
}

#[tokio::test]
async fn while_a_server_runs_or_with_the_wrong_key() {
    let l = lost().await;
    let server = l.control();
    let r = l.run(&["--all"]).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("still running? Stop it first"), "{}", r.err);
    drop(server);
    let wrong = l.dir.path().join("wrong.key");
    private(&wrong, &Identity::generate().to_secret_string());
    let args = ["--project", PROJECT, "--newest", "--recovery-key-file"];
    let e = l
        .refused(&[&args[..], &[wrong.to_str().unwrap()]].concat())
        .await;
    assert!(e.contains("is this the recovery key?"), "{e}");
    let e = l.refused(&["--project", "nobodys", "--newest"]).await;
    assert!(e.contains("no project nobodys"), "{e}");
}
