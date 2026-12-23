//! Stopped at any point, by an error, a crash or a signal: nothing, or all of it, and a rerun
//! finishes.

use super::super::choose::newest;
use super::super::place::{left_over, not_placed, unfinished};
use super::*;
use anyhow::{Result, bail};
use jkbase_control::store::FileFound;

const STEPS: [Step; 4] = [Step::Fetched, Step::Noted, Step::Linked, Step::Completed];

/// Place [`PROJECT`]'s newest, `after` each step.
async fn place(
    l: &New,
    stop: &Interrupt,
    after: &dyn Fn(Step) -> Result<()>,
) -> Result<(), String> {
    let control = l.control();
    let host = Opener::Host(l.host_key());
    let n = newest(&control, PROJECT, true, now_unix(), &again(true)).unwrap();
    let s3 = l.s3.client();
    let done = placer(l, &control, &s3, &host, stop, after)
        .place(&n.picked)
        .await;
    done.map(|_| ()).map_err(|f| f.ending)
}

impl New {
    /// The id [`PROJECT`]'s one copy has as a backup, and its file.
    fn one(&self) -> (String, PathBuf) {
        let id = backup_id(&copies(&self.control(), PROJECT)[0]);
        let file = self.backups().committed_path(PROJECT, &id).unwrap();
        (id, file)
    }

    /// The backup is there, whole, for a rerun to finish, and `ending` says so.
    fn assert_unfinished(&self, ending: &str) {
        let (id, file) = self.one();
        assert_eq!(ending, unfinished(PROJECT, &id));
        assert!(std::fs::read(file).unwrap() == database(PROJECT, 1));
        let rows = self.control().list_db_backups(PROJECT).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, BackupStatus::Pending);
        assert!(!self.staging().exists());
    }
}

#[tokio::test]
async fn after_an_error_file_row_and_ending_agree() {
    for at in STEPS {
        let l = lost().await;
        let fails = |s| if s == at { bail!("failed") } else { Ok(()) };
        let ending = place(&l, &Interrupt::default(), &fails).await.unwrap_err();
        assert!(!l.staging().exists(), "{at:?}");
        if at == Step::Completed {
            assert!(ending.contains("is in place and whole"), "{ending}");
            let (id, _) = l.one();
            let command = format!("\n  jkbase db restore {id} --project {PROJECT}");
            assert!(ending.ends_with(&command), "{ending}");
        } else if at == Step::Linked {
            l.assert_unfinished(&ending);
        } else {
            assert_eq!(ending, not_placed(PROJECT), "{at:?}");
            assert!(l.stored().is_empty(), "{at:?}");
        }
        l.done(&["--project", PROJECT, "--newest"]).await;
        l.assert_placed(PROJECT, TENANT, 1);
    }
}

#[tokio::test]
async fn after_a_crash_a_rerun_finishes() {
    for at in STEPS {
        let l = lost().await;
        let left = l.dir.path().join("left");
        // An error cleans up, so the disk is put back as it was at the step.
        let crash = |s| {
            if s == at {
                let mut cp = std::process::Command::new("cp");
                let done = cp.arg("-a").args([&l.data(), &left]).status()?;
                assert!(done.success());
                bail!("crashed");
            }
            Ok(())
        };
        place(&l, &Interrupt::default(), &crash).await.unwrap_err();
        std::fs::remove_dir_all(l.data()).unwrap();
        std::fs::rename(&left, l.data()).unwrap();
        assert!(l.staging().join("backup.tar").exists());
        let mode = l.staging().metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // Only a complete one can be restored.
        let rows = l.control().list_db_backups(PROJECT).unwrap();
        let complete = rows.iter().any(|b| b.status == BackupStatus::Complete);
        assert_eq!(complete, at == Step::Completed, "{at:?}");
        assert_eq!(rows.len(), (at != Step::Fetched) as usize);
        // Whatever is run next, if only to look, the opened copy goes.
        l.done(&["--project", PROJECT]).await;
        assert!(!l.staging().exists(), "{at:?}");
        l.done(&["--project", PROJECT, "--newest"]).await;
        l.assert_placed(PROJECT, TENANT, 1);
    }
}

#[tokio::test]
async fn a_signal_cleans_up_or_waits() {
    let l = lost().await;
    let stop = Interrupt::default();
    let mut said = Vec::new();
    let said_cell = std::cell::RefCell::new(&mut said);
    let fetched = |s| {
        assert_eq!(s, Step::Fetched);
        assert!(l.staging().join("backup.tar").exists());
        assert_eq!(stop.hit(&mut **said_cell.borrow_mut(), || 7), Some(7));
        assert!(!l.staging().exists());
        bail!("the process ended")
    };
    place(&l, &stop, &fetched).await.unwrap_err();
    let want = not_placed(PROJECT);
    assert_eq!(
        String::from_utf8(said).unwrap(),
        format!("\nStopped.\n{want}\n")
    );
    assert!(l.stored().is_empty());

    for at in [Step::Noted, Step::Linked, Step::Completed] {
        let l = lost().await;
        let stop = Interrupt::default();
        let placing = |s| {
            if s == at {
                assert_eq!(stop.hit(&mut Vec::new(), || 7), None, "{s:?}");
                assert!(l.staging().exists());
            }
            Ok(())
        };
        place(&l, &stop, &placing).await.unwrap();
        l.assert_placed(PROJECT, TENANT, 1);
        let mut said = Vec::new();
        assert_eq!(stop.hit(&mut said, || 7), Some(7));
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("is in place and whole"), "{said}");
    }
}

/// A file that is the copy may be the only one left: no failing rerun deletes it, and it can still
/// be deleted by hand.
#[tokio::test]
async fn a_whole_file_outlives_a_failing_rerun() {
    let l = lost().await;
    let fails_at = |at| move |s| if s == at { bail!("failed") } else { Ok(()) };
    let stop = Interrupt::default();
    place(&l, &stop, &fails_at(Step::Linked)).await.unwrap_err();
    for at in [Step::Fetched, Step::Noted, Step::Linked] {
        let ending = place(&l, &stop, &fails_at(at)).await.unwrap_err();
        l.assert_unfinished(&ending);
    }
    let (id, file) = l.one();
    // One that fails before it can tell what the file is says that it is there, and no more.
    let key = l.dir.path().join("another.key");
    private(&key, &Identity::generate().to_secret_string());
    let args = ["--newest", "--recovery-key-file", key.to_str().unwrap()];
    let r = l.run(&[&["--project", PROJECT][..], &args].concat()).await;
    assert_eq!(r.code, 1);
    let ending = left_over(PROJECT, &id);
    assert!(r.err.contains(&ending), "{}", r.err);
    l.assert_unfinished(&unfinished(PROJECT, &id));

    let out = l.done(&["--project", PROJECT]).await;
    let not_whole = format!(", here as {id} but NOT finished: bring it back again\n");
    assert!(out.ends_with(&not_whole), "{out}");
    // Also one no row knew of, as `restore-control --replace` leaves them.
    l.control().delete_db_backup(PROJECT, &id).unwrap();
    let ending = place(&l, &stop, &fails_at(Step::Noted)).await.unwrap_err();
    l.assert_unfinished(&ending);
    l.done(&["--project", PROJECT, "--discard", &id]).await;
    assert!(!file.exists() && l.stored().is_empty());
}

/// It restores nothing, so it doesn't stay to be taken for a backup.
#[tokio::test]
async fn a_row_whose_file_is_gone_goes_too() {
    for at in [Step::Fetched, Step::Noted] {
        let l = lost().await;
        l.done(&["--project", PROJECT, "--newest"]).await;
        let (_, file) = l.one();
        std::fs::remove_file(file).unwrap();
        let out = l.done(&["--project", PROJECT]).await;
        assert!(out.contains("but its file is GONE"), "{out}");
        let stop = Interrupt::default();
        let files_then = std::cell::Cell::new(9);
        let fails = |s| {
            files_then.set(files(&l.backups().root().join(PROJECT)).len());
            if s == at { bail!("failed") } else { Ok(()) }
        };
        let ending = place(&l, &stop, &fails).await.unwrap_err();
        assert_eq!(files_then.get(), 0);
        assert_eq!(ending, not_placed(PROJECT));
        assert!(l.stored().is_empty(), "{at:?}");
    }
}

/// Found damaged since it was placed: the list says what to do, and doing it mends the row.
#[tokio::test]
async fn a_damaged_one_is_brought_back_again() {
    let l = lost().await;
    let args = ["--project", PROJECT, "--newest"];
    l.done(&args).await;
    let (id, file) = l.one();
    let row = || l.control().get_db_backup(PROJECT, &id).unwrap().unwrap();
    let placed = row();
    assert!(placed.is_good() && !placed.is_unchecked());
    let mark = || {
        let seen = row();
        let marked = l
            .control()
            .record_db_backup_check(&seen, 1, FileFound::OtherBytes);
        assert!(marked.unwrap() && row().is_damaged());
    };
    std::fs::write(&file, vec![0; placed.size_bytes as usize]).unwrap();
    mark();
    let out = l.done(&["--project", PROJECT]).await;
    let away = format!("here as {id} but DAMAGED: move {} away", file.display());
    assert!(out.contains(&away), "{out}");
    let refused = l.refused(&args).await;
    assert!(refused.contains("move it away"), "{refused}");
    assert!(row().is_damaged());
    std::fs::remove_file(&file).unwrap();
    l.done(&args).await;
    assert_eq!(l.assert_placed(PROJECT, TENANT, 1), id);
    assert!(row().is_good() && row().sha256 == placed.sha256);

    // The mark is out of date: the file is found whole.
    mark();
    let out = l.done(&args).await;
    assert!(out.contains("already here, whole"), "{out}");
    assert!(row().is_good());
    assert_eq!(row().manifest_summary, placed.manifest_summary);
}

/// `--all`, ended by a signal while the second is fetched: the first's owner needs its command.
#[tokio::test]
async fn a_signal_in_all_says_what_is_placed_already() {
    let l = lost().await;
    let stop = std::rc::Rc::new(Interrupt::default());
    let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (at, to, fetched) = (stop.clone(), said.clone(), std::cell::Cell::new(0));
    let second = move |s| {
        fetched.set(fetched.get() + usize::from(s == Step::Fetched));
        if fetched.get() == 2 {
            at.hit(&mut *to.borrow_mut(), || ()).unwrap();
            bail!("the process ended");
        }
        Ok(())
    };
    let r = l.run_after(&["--all"], &stop, Box::new(second)).await;
    assert_eq!(r.code, 1);
    let id = l.assert_placed(OTHER, "tenant-other", 1);
    let said = String::from_utf8(said.take()).unwrap();
    assert!(said.contains(&not_placed(PROJECT)), "{said}");
    let command = format!("\n  jkbase db restore {id} --project {OTHER}\n");
    assert!(said.contains(&command), "{said}");
}

/// The next project's choice fails: what is said if the run ends then is of that one.
#[tokio::test]
async fn what_is_said_at_a_signal_is_of_the_project_in_hand() {
    let l = lost().await;
    let copy = copies(&l.control(), PROJECT).remove(0).record;
    l.control()
        .record_copy_verdict(&copy.name, &copy.version_id, false, now_unix())
        .unwrap();
    let stop = Interrupt::default();
    let r = l.typed("restore-db", &["--all"], &stop).await;
    assert!(r.err.contains("found BAD"), "{}", r.err);
    let mut said = Vec::new();
    stop.hit(&mut said, || ()).unwrap();
    let said = String::from_utf8(said).unwrap();
    let start = format!("\nStopped.\n{}\n", not_placed(PROJECT));
    assert!(said.starts_with(&start), "{said}");
}

/// What can't be cleaned up is an error, but the backups count as what they are: placed.
#[tokio::test]
async fn placed_but_not_cleaned_up() {
    let l = lost().await;
    let stuck = l.staging().join("stuck");
    let dir = stuck.clone();
    let mode = |m| std::fs::Permissions::from_mode(m);
    let stick = move |s| {
        if s == Step::Completed && !dir.exists() {
            std::fs::create_dir(&dir)?;
            std::fs::write(dir.join("f"), b"")?;
            std::fs::set_permissions(&dir, mode(0o500))?;
        }
        Ok(())
    };
    for args in [&["--project", PROJECT, "--newest"][..], &["--all"]] {
        let stop = Interrupt::default();
        let r = l.run_after(args, &stop, Box::new(stick.clone())).await;
        std::fs::set_permissions(&stuck, mode(0o700)).unwrap();
        assert_eq!(r.code, 1);
        assert!(r.err.contains("Not put right by this run: "), "{}", r.err);
        assert!(!r.err.contains("no backup was placed"), "{}", r.err);
        let id = l.one().0;
        let command = format!("\n  jkbase db restore {id} --project {PROJECT}\n");
        assert!(r.out.contains(&command), "{}", r.out);
        if args == ["--all"] {
            let e = format!("Error: placed, but not all went well for {OTHER}, {PROJECT}:");
            assert!(r.err.contains(&e), "{}", r.err);
        }
        std::fs::remove_dir_all(l.staging()).unwrap();
        assert_eq!(l.stored().len(), if args == ["--all"] { 2 } else { 1 });
    }
}

/// Told to stop during the last one: there is no rest to run it again for.
#[tokio::test]
async fn a_signal_during_the_last_of_all_stops_nothing() {
    let l = lost().await;
    let stop = std::rc::Rc::new(Interrupt::default());
    let (at, noted) = (stop.clone(), std::cell::Cell::new(0));
    let during_last = move |s| {
        noted.set(noted.get() + usize::from(s == Step::Noted));
        if s == Step::Noted && noted.get() == 2 {
            assert_eq!(at.hit(&mut Vec::new(), || ()), None);
        }
        Ok(())
    };
    let r = l.run_after(&["--all"], &stop, Box::new(during_last)).await;
    assert!(stop.asked());
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(l.stored().len(), 2);
}

/// Told to stop while one is put in place, `--all` ends that one and starts no other.
#[tokio::test]
async fn a_signal_put_off_stops_all_after_the_one() {
    let l = lost().await;
    let stop = Interrupt::default();
    stop.placing("halfway");
    assert_eq!(stop.hit(&mut Vec::new(), || ()), None);
    let r = l.typed("restore-db", &["--all"], &stop).await;
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("stopped as told, after 1 of 2 projects"),
        "{}",
        r.err
    );
    assert_eq!(l.stored().len(), 1);
    assert_eq!(
        r.out.matches("\n  jkbase db restore ").count(),
        1,
        "{}",
        r.out
    );
}

#[tokio::test]
async fn told_to_stop_all_still_names_what_failed() {
    let l = lost().await;
    let stop = Interrupt::default();
    stop.placing("halfway");
    assert_eq!(stop.hit(&mut Vec::new(), || ()), None);
    let fails = |s| {
        if s == Step::Fetched {
            bail!("failed")
        } else {
            Ok(())
        }
    };
    let r = l.run_after(&["--all"], &stop, Box::new(fails)).await;
    assert_eq!(r.code, 1);
    for said in [
        "stopped as told, after 1 of 2 projects",
        &format!("no backup was placed for 1 of 1 projects: {OTHER}."),
    ] {
        assert!(r.err.contains(said), "{}", r.err);
    }
}
