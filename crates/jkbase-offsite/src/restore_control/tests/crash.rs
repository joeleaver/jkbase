//! A crash after any step leaves the control store that was live, or the restored one, and a rerun
//! finishes.

use super::*;
use anyhow::bail;

pub(super) const STEPS: [Step; 5] = [
    Step::Fetched,
    Step::Moved,
    Step::Guarded,
    Step::Kept,
    Step::Installed,
];

/// Leave the machine as a crash at `at` does: an error there cleans up, so the data dir as it was
/// at the step is put back.
pub(super) async fn crash(l: &Lost, at: Step, replace: bool) {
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
        old.record_control_store_sent(4242, "v1").unwrap();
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
/// key and the hold; only once the new store is in place does the rest stay with it.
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
            l.assert_restored();
            continue;
        }
        let mut now = tree(&l.data(), &[]);
        now.remove(&Path::new("objectstore").join(NEW_HOST_HOLD))
            .expect("the hold");
        assert!(now == was, "{at:?}: {:?}", now.keys());
        assert_eq!(disk::set_aside(&l.data()).unwrap(), [] as [PathBuf; 0]);
    }
}

/// Ctrl-C at the question takes the opened store along; while things are put in place, it waits.
#[tokio::test]
async fn a_signal_cleans_up_or_waits() {
    let l = lost().await;
    let stop = Interrupt::default();
    let staging = l.data().join(STAGING);
    let said = std::cell::RefCell::new(Vec::new());
    let at_question = |_: &SnapshotFacts, _: &[String]| {
        assert!(staging.join(install::LIVE).exists());
        assert_eq!(stop.hit(&mut *said.borrow_mut(), || 7), Some(7));
        assert!(!staging.exists());
        bail!("the process ended")
    };
    l.refused(|r| {
        r.interrupt = Some(&stop);
        r.confirm = &at_question;
    })
    .await;
    let nothing = endings::said(&l, Live::Nothing, true);
    let said = String::from_utf8(said.take()).unwrap();
    assert_eq!(said, format!("\nStopped.\n{nothing}\n"));
    for at in [Step::Guarded, Step::Kept, Step::Installed] {
        let l = lost().await;
        let stop = Interrupt::default();
        let placing = |s| {
            if s == at {
                let mut said = Vec::new();
                assert_eq!(stop.hit(&mut said, || 7), None, "{s:?}");
                let said = String::from_utf8(said).unwrap();
                assert!(said.contains("wait a moment"), "{said}");
                assert!(l.data().join(STAGING).exists());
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
        // Done, and its report not yet out.
        let mut said = Vec::new();
        assert_eq!(stop.hit(&mut said, || 7), Some(7));
        let restored = endings::said(&l, Live::Restored, true);
        let said = String::from_utf8(said).unwrap();
        assert_eq!(said, format!("\nStopped.\n{restored}\n"));
    }
}

/// Whenever a signal falls while a run begins, it never says that nothing was changed once the
/// hold is up.
#[tokio::test]
async fn a_signal_at_the_start_never_denies_the_hold() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let untouched = format!("\nStopped.\n{}\n", ending::UNTOUCHED);
    for _ in 0..100 {
        let dir = tempfile::tempdir().unwrap();
        let hold = hold::path(&dir.path().join("objectstore"));
        let (stop, done) = (Interrupt::default(), AtomicBool::new(false));
        stop.idle(ending::UNTOUCHED.into());
        std::thread::scope(|s| {
            let signals = s.spawn(|| {
                while !done.load(Relaxed) {
                    let mut said = Vec::new();
                    let up = stop.hit(&mut said, || hold.exists()).unwrap();
                    assert!(!up || said != untouched.as_bytes());
                }
            });
            // It awaits nothing.
            let run = run_on(dir.path(), false, &stop, async |_| bail!("enough"));
            let ended = futures_util::FutureExt::now_or_never(run);
            done.store(true, Relaxed);
            assert!(ended.unwrap().is_err());
            signals.join().unwrap();
        });
        assert!(hold.exists());
    }
}

/// The list of needs is never behind the store that is live, whenever a run ends: an old build of
/// the mail edge, started before the server, would lose mail (docs/start-check.md).
#[tokio::test]
async fn the_list_of_needs_goes_live_before_its_store() {
    use jkbase_common::needs::{EDGE, MAILBOXES, Need};
    let old_need = Need {
        name: "old",
        services: &[EDGE],
    };
    let list = |l: &Lost| {
        let text = std::fs::read_to_string(l.data().join(NEEDS_FILE)).unwrap_or_default();
        (text.contains("mailboxes server,edge"), text.contains("old"))
    };
    for at in [Step::Kept, Step::Installed] {
        for replace in [false, true] {
            let (u, want, files) = before().await;
            let elsewhere = u.work().join("needs");
            u.r.control.add_need(&elsewhere, &MAILBOXES, 1).unwrap();
            send(&u, &u.r.sender, Some(now_unix())).await;
            let l = lose(u, want, files);
            if replace {
                let old = Store::open(&l.live()).unwrap();
                old.add_need(&l.data().join(NEEDS_FILE), &old_need, 1)
                    .unwrap();
            }
            let fail = |s| {
                ensure!(s != at, "failed");
                Ok(())
            };
            crash(&l, at, replace).await;
            assert_eq!(list(&l), (true, replace), "{at:?}");
            if at == Step::Kept {
                // Failed, not crashed: as it was before that run.
                l.run(|r| {
                    r.replace = replace;
                    r.after = &fail;
                })
                .await
                .unwrap_err();
                assert_eq!(list(&l), (true, replace));
            }
            l.run(|r| r.replace = true).await.unwrap();
            assert_eq!(list(&l), (true, false));
        }
    }
}
