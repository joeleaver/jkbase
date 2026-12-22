//! Stopped at any point, by an error, a crash or a signal: nothing, or all of it, and a rerun
//! finishes.

use super::super::choose::newest;
use super::*;
use anyhow::{Result, bail};

const STEPS: [Step; 4] = [Step::Fetched, Step::Noted, Step::Linked, Step::Completed];

/// Place [`PROJECT`]'s newest, `after` each step.
async fn place(
    l: &New,
    stop: &Interrupt,
    after: &dyn Fn(Step) -> Result<()>,
) -> Result<(), String> {
    let control = l.control();
    let host = Opener::Host(l.host_key());
    let n = newest(&control, PROJECT, true, now_unix()).unwrap();
    let s3 = l.s3.client();
    let done = placer(l, &control, &s3, &host, stop, after)
        .place(&n.picked)
        .await;
    done.map(|_| ()).map_err(|f| f.ending)
}

#[tokio::test]
async fn an_error_takes_everything_back() {
    for at in STEPS {
        let l = lost().await;
        let fails = |s| if s == at { bail!("failed") } else { Ok(()) };
        let ending = place(&l, &Interrupt::default(), &fails).await.unwrap_err();
        assert!(!l.staging().exists(), "{at:?}");
        if at == Step::Completed {
            assert!(ending.contains("is in place and whole"), "{ending}");
        } else {
            assert_eq!(ending, super::super::place::not_placed(PROJECT), "{at:?}");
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
    let want = super::super::place::not_placed(PROJECT);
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
