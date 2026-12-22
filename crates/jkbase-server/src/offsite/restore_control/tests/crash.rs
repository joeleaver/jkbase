//! A crash after any step leaves the control store that was live, or the restored one, and a rerun
//! finishes.

use super::*;
use anyhow::bail;

const STEPS: [Step; 5] = [
    Step::Fetched,
    Step::Moved,
    Step::Guarded,
    Step::Kept,
    Step::Installed,
];

/// Leave the machine as a crash at `at` does: an error there cleans up, so the data dir as it was
/// at the step is put back.
async fn crash(l: &Lost, at: Step, replace: bool) {
    let left = l.dir.path().join("left");
    let copy = |from: &Path, to: &Path| {
        let done = std::process::Command::new("cp")
            .arg("-a")
            .args([from, to])
            .status()
            .unwrap();
        assert!(done.success());
    };
    let after = |s| {
        if s != at {
            return Ok(());
        }
        copy(&l.data(), &left);
        bail!("crashed")
    };
    let e = l
        .run(|r| {
            r.replace = replace;
            r.after = &after;
        })
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("crashed"), "{e:#}");
    std::fs::remove_dir_all(l.data()).unwrap();
    std::fs::rename(&left, l.data()).unwrap();
    assert!(l.data().join(STAGING).exists());
}

#[tokio::test]
async fn on_an_empty_machine() {
    for at in STEPS {
        let l = lost().await;
        crash(&l, at, false).await;
        assert_eq!(l.live().exists(), at == Step::Installed, "{at:?}");
        let key = std::fs::read(l.host_key()).ok();
        assert_eq!(key.is_some(), at != Step::Fetched, "{at:?}");
        if at == Step::Installed {
            // Done but for staging, and saying so is safe: it isn't replaced unasked.
            l.run(|_| {}).await.unwrap_err();
            assert!(!l.data().join(STAGING).exists(), "secrets were left");
            l.run(|r| r.replace = true).await.unwrap();
        } else {
            let r = l.run(|_| {}).await.unwrap();
            assert_eq!(r.host_key_made, key.is_none());
        }
        if let Some(k) = key {
            assert_eq!(std::fs::read(l.host_key()).unwrap(), k, "{at:?}");
        }
        l.assert_restored();
    }
}

#[tokio::test]
async fn over_an_existing_store() {
    for at in STEPS {
        let l = lost().await;
        let old = Store::open(&l.live()).unwrap();
        old.record_control_store_sent(4242).unwrap();
        drop(old);
        crash(&l, at, true).await;
        let live = Store::open(&l.live()).unwrap();
        let is_old = live.control_store_sent_unix().unwrap() == Some(4242);
        assert_eq!(is_old, at != Step::Installed, "{at:?}");
        drop(live);
        l.run(|r| r.replace = true).await.unwrap();
        l.assert_restored();
        // The one there was is kept, whatever else is.
        let kept = std::fs::read_dir(l.data()).unwrap().map(|f| f.unwrap());
        let kept = kept.filter(|f| f.file_name().to_string_lossy().contains(".replaced-"));
        let sent = kept.map(|f| {
            let s = Store::open(&f.path()).unwrap();
            s.control_store_sent_unix().unwrap()
        });
        assert!(sent.into_iter().any(|s| s == Some(4242)), "{at:?}");
    }
}

/// Whatever the step, a restore that fails or panics leaves the disk as it was, but for the host
/// key; only once the new store is in place does the rest stay with it.
#[tokio::test]
async fn an_error_or_a_panic_takes_everything_back() {
    for (at, panics) in STEPS.into_iter().flat_map(|s| [(s, false), (s, true)]) {
        let l = lost().await;
        Store::open(&l.live()).unwrap();
        for p in ["hosting/other/v1/f", "git/other.git/HEAD", "logs/other/l"] {
            let p = l.data().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"other's").unwrap();
        }
        let was = tree(&l.data(), &[]);
        let after = |s| {
            if s != at {
                return Ok(());
            }
            assert!(!panics, "a reader broke");
            bail!("failed")
        };
        let e = l.run(|r| {
            r.replace = true;
            r.after = &after;
        });
        let e = format!("{:#}", e.await.unwrap_err());
        assert!(
            e.contains(["failed", "damaged or forged"][panics as usize]),
            "{e}"
        );
        assert!(!l.data().join(STAGING).exists());
        if at == Step::Installed {
            assert!(
                e.contains("is in place") && e.contains(NEW_HOST_HOLD),
                "{e}"
            );
            l.assert_restored();
            continue;
        }
        let mut now = tree(&l.data(), &[]);
        // The old store's second name goes on to be the only one of a store replaced later.
        now.retain(|p, _| !p.to_string_lossy().contains(".replaced-"));
        assert!(now == was, "{at:?}: {:?}", now.keys());
        assert!(!e.contains(NEW_HOST_HOLD), "{e}");
        assert_eq!(disk::set_aside(&l.data()).unwrap(), [] as [PathBuf; 0]);
    }
}

/// One an earlier run or crash left isn't this run's to remove, but is told of.
#[tokio::test]
async fn a_hold_that_was_there_stays_and_the_error_says_so() {
    let l = lost().await;
    crash(&l, Step::Guarded, false).await;
    let fail = |s| {
        if s == Step::Kept {
            bail!("failed")
        } else {
            Ok(())
        }
    };
    let e = format!("{:#}", l.run(|r| r.after = &fail).await.unwrap_err());
    assert!(e.contains("failed") && e.contains(NEW_HOST_HOLD), "{e}");
    assert!(l.hold().exists() && !l.live().exists());
    l.run(|_| {}).await.unwrap();
    l.assert_restored();
}

/// Ctrl-C at the question takes the opened store along; while things are put in place, it waits.
#[tokio::test]
async fn a_signal_cleans_up_or_waits() {
    let l = lost().await;
    let stop = Interrupt::default();
    let staging = l.data().join(STAGING);
    let at_question = |_: &SnapshotFacts, _: &[String]| {
        assert!(staging.join(install::LIVE).exists());
        assert_eq!(stop.hit(|| 7), Some(7));
        assert!(!staging.exists());
        bail!("the process ended")
    };
    l.refused(|r| {
        r.interrupt = Some(&stop);
        r.confirm = &at_question;
    })
    .await;
    let placing = |s| {
        if matches!(s, Step::Guarded | Step::Kept | Step::Installed) {
            assert_eq!(stop.hit(|| 7), None, "{s:?}");
            assert!(staging.exists());
        }
        Ok(())
    };
    l.run(|r| {
        r.interrupt = Some(&stop);
        r.after = &placing;
    })
    .await
    .unwrap();
    l.assert_restored();
    assert_eq!(stop.hit(|| 7), Some(7));
}
