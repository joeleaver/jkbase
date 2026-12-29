//! Every way a run can end, by the point reached, what stopped it and the machine it began on: the
//! whole of what is said, held against what is on the disk; and that doing as it says ends in a
//! restored machine with nothing lost.

use super::crash::{STEPS, crash};
use super::refuse::newest;
use super::replace::{all_in, fill, register};
use super::*;
use anyhow::bail;
use std::cell::RefCell;

/// The machine before the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    Empty,
    /// Files of a project, and no store to say whose.
    Files,
    /// A control store, and files of a project only it has.
    Old,
    /// The same after a run over it was cut off with those files set aside.
    CutOff,
}
use Before::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Without `--replace`.
    NotToReplace,
    /// A server is running.
    InUse,
    /// Without `--set-all-aside`.
    NotToldWhose,
    WrongKey,
    Damaged,
    Full,
    SaidNo,
    CtrlC,
    Fails(Step),
    Panics(Step),
}
use Stop::*;

/// Of this project are the files that are there.
const HERE: &str = "here-only";

fn aside_dirs(l: &Lost) -> Vec<PathBuf> {
    disk::set_aside(&l.data()).unwrap()
}

/// All that is said, for the control store that is `live`.
pub(super) fn said(l: &Lost, live: Live, hold_up: bool) -> String {
    let hold = l.hold();
    let hold = hold.display();
    let mut s = String::from(match live {
        Live::Nothing => {
            "Nothing is restored: this machine has no control store. Don't start the server: it \
             would make an empty one, and delete the files of projects it finds here.\n\
             Next: run this again, once what stopped it is put right.\n"
        }
        Live::Old => {
            "Nothing is restored: the control store that was here is still the live one, and this \
             run didn't change it.\n\
             Next: to restore, keep the server stopped, and run this again, once what stopped it \
             is put right.\n"
        }
        Live::Restored => {
            "The restored control store is in place and whole, but what comes after that didn't \
             finish. Don't start the server yet.\n\
             Next: run this again with --replace and the same copy (--version). That is safe, and \
             prints the report.\n"
        }
    });
    let aside = aside_dirs(l);
    if !aside.is_empty() {
        s += "Files that this run or an earlier one set aside are in:\n";
        for d in aside {
            s += &format!("  {}\n", d.display());
        }
        s += "Nothing deletes them. If a run was cut off, files of projects that belong here may \
              be among them: put those back before the hold is removed (the guide says how).\n";
    }
    let kept = install::all_kept(&l.data()).unwrap();
    if !kept.is_empty() {
        s += "Control stores that this run or an earlier one kept, any of which may have the only \
              keys to some files, are:\n";
        for p in kept {
            s += &format!("  {}\n", p.display());
        }
    }
    if hold_up {
        s += &format!(
            "{hold} is up: while it is there, a server here deletes nothing from the slow tier. \
             Leave it until every project's files are restored (docs/restore-control.md, step \
             7).\n"
        );
        if live == Live::Old {
            s += "Remove it sooner only to go on with the control store that is here, and only if \
                  that is this server's real one and its projects' files are all in place.\n";
        }
    } else {
        s += &format!(
            "There is no {hold}: a server started here now may delete slow-tier objects that no \
             index on this machine names.\n"
        );
    }
    s + "See docs/restore-control.md, \"If it stops halfway\"."
}

async fn machine(before: Before) -> Lost {
    let (u, want, files) = super::before().await;
    let like = u.r.control.get_project(PROJECT).unwrap().unwrap();
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    if matches!(before, Old | CutOff) {
        let old = Store::open(&l.live()).unwrap();
        register(&old, HERE, &like);
        old.record_control_store_sent(4242, "v1").unwrap();
    }
    if before != Empty {
        fill(&l, HERE);
    }
    if before == CutOff {
        crash(&l, Step::Guarded, true).await;
        assert!(all_in(&aside_dirs(&l)[0], HERE));
    }
    l
}

/// Whether `before` can be stopped by `stop`.
fn happens(before: Before, stop: Stop) -> bool {
    match stop {
        NotToReplace | InUse => matches!(before, Old | CutOff),
        NotToldWhose => before == Files,
        _ => true,
    }
}

async fn ends(before: Before, stop: Stop) {
    let what = format!("{before:?}, {stop:?}");
    let l = machine(before).await;
    let had_store = matches!(before, Old | CutOff);
    let was = tree(&l.data(), &[STAGING]);
    let mut good = Vec::new();
    newest(&l, |d| good = d.clone());
    if stop == Damaged {
        newest(&l, |d| d.truncate(good.len() / 2));
    }
    let server = (stop == InUse).then(|| Store::open(&l.live()).unwrap());

    let interrupt = Interrupt::default();
    let printed = RefCell::new(Vec::new());
    let question = |_: &SnapshotFacts, _: &[String]| match stop {
        SaidNo => bail!("not confirmed"),
        CtrlC => {
            let done = interrupt.hit(&mut *printed.borrow_mut(), || ());
            assert_eq!(done, Some(()));
            bail!("the process ended");
        }
        _ => Ok(()),
    };
    let after = |s| {
        match stop {
            Fails(at) if at == s => bail!("failed"),
            Panics(at) => assert!(at != s, "broke"),
            _ => {}
        }
        Ok(())
    };
    let full = |_: &Path| {
        Ok(Free {
            bytes: SPARE_BYTES,
            files: None,
            block: 4096,
        })
    };
    let key = if stop == WrongKey {
        Identity::generate()
    } else {
        l.key()
    };
    let e = l.run_with(key, |r| {
        r.replace = had_store && stop != NotToReplace;
        r.set_all_aside = before == Files && stop != NotToldWhose;
        r.interrupt = Some(&interrupt);
        r.confirm = &question;
        r.after = &after;
        if stop == Full {
            r.disk = &full;
        }
    });
    let e = format!("{:#}", e.await.unwrap_err());
    drop(server);
    newest(&l, |d| *d = good);

    // What is on the disk.
    let live = match stop {
        Fails(Step::Installed) | Panics(Step::Installed) => Live::Restored,
        _ if had_store => Live::Old,
        _ => Live::Nothing,
    };
    // Refused at the door: it may be a machine that lost nothing.
    let hold_up = !matches!(stop, NotToReplace | InUse) || before == CutOff;
    assert_eq!(l.hold().exists(), hold_up, "{what}");
    assert!(!l.data().join(STAGING).exists(), "{what}");
    if live == Live::Restored {
        l.assert_restored();
    } else {
        assert_eq!(l.live().exists(), live == Live::Old, "{what}");
        let mut now = tree(&l.data(), &[]);
        let hold = Path::new("objectstore").join(NEW_HOST_HOLD);
        if !was.contains_key(&hold) {
            now.remove(&hold);
        }
        // A server that ran wrote to its store.
        if stop == InUse {
            now.insert(install::LIVE.into(), was[Path::new(install::LIVE)].clone());
        }
        // The empty one the cut-off run made, numbered again.
        let index = ObjectStore::index_path(&Path::new("objectstore").join(PROJECT));
        if let (CutOff, Some(i)) = (before, now.get_mut(&index)) {
            i.clone_from(&was[&index]);
        }
        assert!(now == was, "{what}: {:?}", now.keys());
    }

    // What is said, to the letter: nothing else is claimed.
    let (cause, ending) = e.split_once('\n').unwrap();
    assert_eq!(ending, said(&l, live, hold_up), "{what}");
    assert!(
        !cause.contains("in place") && !cause.contains("nothing was"),
        "{what}: {cause}"
    );
    if stop == CtrlC {
        let printed = String::from_utf8(printed.take()).unwrap();
        assert_eq!(printed, format!("\nStopped.\n{ending}\n"), "{what}");
    }

    // Doing as it says.
    let r = l.run(|r| {
        r.replace = live != Live::Nothing;
        r.set_all_aside = before == Files;
    });
    let r = r.await.unwrap();
    l.assert_restored();
    if before != Empty {
        assert!(
            r.set_aside.iter().any(|d| all_in(d, HERE)),
            "{what}: files lost"
        );
    }
    if had_store {
        let kept = std::fs::read_dir(l.data())
            .unwrap()
            .map(|f| f.unwrap().path());
        let kept = kept.filter(|p| p.to_string_lossy().contains(".replaced-"));
        let mut sent = kept.map(|p| Store::open(&p).unwrap().control_store_sent_unix().unwrap());
        assert!(
            sent.any(|s| s == Some(4242)),
            "{what}: the old store is lost"
        );
    }
}

async fn all_ends(before: Before) {
    let mut n = 0;
    let stops = [
        NotToReplace,
        InUse,
        NotToldWhose,
        WrongKey,
        Damaged,
        Full,
        SaidNo,
        CtrlC,
    ];
    let steps = STEPS.into_iter().flat_map(|s| [Fails(s), Panics(s)]);
    for stop in stops.into_iter().chain(steps) {
        if happens(before, stop) {
            ends(before, stop).await;
            n += 1;
        }
    }
    assert!(n >= 15, "{n}");
}

#[tokio::test]
async fn on_an_empty_machine() {
    all_ends(Empty).await;
}

#[tokio::test]
async fn with_files_and_no_store() {
    all_ends(Files).await;
}

#[tokio::test]
async fn over_an_old_store() {
    all_ends(Old).await;
}

#[tokio::test]
async fn after_a_run_that_was_cut_off() {
    all_ends(CutOff).await;
}

/// Something is where a project's files were: what couldn't go back is named, and where it is.
#[tokio::test]
async fn files_that_cannot_be_moved_back_are_named() {
    let l = machine(Old).await;
    let place = l.data().join("logs").join(HERE);
    let after = |s| {
        if s == Step::Guarded {
            std::fs::create_dir(&place)?;
            std::fs::write(place.join("new"), b"n")?;
            bail!("failed");
        }
        Ok(())
    };
    let e = l.run(|r| {
        r.replace = true;
        r.after = &after;
    });
    let e = format!("{:#}", e.await.unwrap_err());
    let aside = &aside_dirs(&l)[0];
    let moved = aside.join("logs").join(HERE);
    assert!(moved.join("f").exists());
    let want = format!(
        "\nNot put right by this run: these couldn't be moved back: {} to {}: ",
        moved.display(),
        place.display()
    );
    assert!(e.contains(&want), "{e}");
    assert!(
        e.contains(&format!("set aside are in:\n  {}\n", aside.display())),
        "{e}"
    );
    assert!(l.hold().exists() && l.data().join("hosting").join(HERE).exists());
}

/// Staging holds every secret: if it can't be removed, that is said, whatever else went well.
#[tokio::test]
async fn staging_that_cannot_be_removed_is_named() {
    for (at, fails) in [(Step::Moved, true), (Step::Installed, false)] {
        let l = lost().await;
        let stuck = l.data().join(STAGING).join("stuck");
        let mode = |m| std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(m));
        let after = |s| {
            if s == at {
                std::fs::create_dir_all(stuck.join("in"))?;
                mode(0o500)?;
                anyhow::ensure!(!fails, "failed");
            }
            Ok(())
        };
        let e = format!("{:#}", l.run(|r| r.after = &after).await.unwrap_err());
        mode(0o700).unwrap();
        let left = format!(
            "\n{} is left, with every secret",
            l.data().join(STAGING).display()
        );
        assert!(e.contains(&left), "{e}");
        assert_eq!(
            e.contains("The restored control store is in place"),
            !fails,
            "{e}"
        );
        assert_eq!(e.contains("Nothing is restored"), fails, "{e}");
        assert_eq!(l.live().exists(), !fails);
        l.run(|r| r.replace = !fails).await.unwrap();
        l.assert_restored();
    }
}
