//! Stopped at any point, by an error, a crash or a signal: the old disk or the new one, whole, and a
//! rerun finishes.

use super::super::place::{in_place_ending, not_placed};
use super::*;
use anyhow::bail;
use std::rc::Rc;

const STEPS: [Step; 6] = [
    Step::Fetched,
    Step::Forgot,
    Step::Owned,
    Step::Kept,
    Step::Noted,
    Step::Placed,
];
const NEWEST: [&str; 3] = ["--project", P, "--newest"];
const REPLACE: [&str; 5] = ["--project", P, "--newest", "--replace", "--yes"];
const OLD: &[u8] = b"the one in use";

/// A lost disk, or one to be replaced; its app slept.
async fn machine(replace: bool) -> (New, Vec<u8>, &'static [&'static str]) {
    let (l, p, _) = lost().await;
    l.sleep(P);
    if replace {
        l.make_disk(P, OLD);
        return (l, p, &REPLACE);
    }
    (l, p, &NEWEST)
}

/// Each step there is, with a disk to be replaced and without.
fn cases() -> impl Iterator<Item = (bool, Step)> {
    let all = [false, true]
        .into_iter()
        .flat_map(|r| STEPS.map(|s| (r, s)));
    all.filter(|(replace, s)| *replace || *s != Step::Kept)
}

#[tokio::test]
async fn after_an_error() {
    for (replace, at) in cases() {
        let (l, p, args) = machine(replace).await;
        let hit = Rc::new(Cell::new(false));
        let seen = hit.clone();
        let fails = Box::new(move |s| {
            if s == at {
                seen.set(true);
                bail!("failed");
            }
            Ok(())
        });
        let r = l.run_after(args, &Interrupt::default(), fails).await;
        let what = format!("{replace} {at:?}: {}", r.err);
        assert!(r.code == 1 && hit.get(), "{what}");
        assert!(!l.staging().exists(), "{what}");
        assert_eq!(l.remembers(P), at == Step::Fetched, "{what}");
        let copy = l.copies(P).remove(0);
        if at == Step::Placed {
            assert!(r.err.contains(&in_place_ending(P)), "{what}");
            assert!(r.out.contains("In place: shop."), "{what}");
            l.assert_placed(P, &p, &copy);
            // As it says.
            l.done(&NEWEST).await;
        } else {
            let ending = not_placed(P, at != Step::Fetched);
            assert!(r.err.contains(&ending), "{what}");
            // Nothing but what was there.
            let left: Vec<_> = l.files().into_values().collect();
            match replace {
                true => assert!(left.contains(&OLD.to_vec()), "{what}"),
                false => assert!(!l.disk(P).exists(), "{what}"),
            }
            let memory = usize::from(at == Step::Fetched);
            assert_eq!(left.len(), usize::from(replace) + memory, "{what}");
            l.done(args).await;
        }
        l.assert_placed(P, &p, &copy);
        assert_eq!(l.kept(P).len(), usize::from(replace), "{what}");
        assert!(l.kept(P).iter().all(|k| k == OLD), "{what}");
    }
}

/// Run it and crash at `at`. An error cleans up, so the disk is put back as it was at the step: by
/// renames, which keep the files what they are.
pub(super) async fn crash(l: &New, args: &[&str], at: Step) {
    let (data, left) = (l.data(), l.at("left"));
    let to = left.clone();
    let crash = Box::new(move |s| {
        if s == at {
            std::fs::rename(&data, &to)?;
            std::fs::create_dir(&data)?;
            bail!("crashed");
        }
        Ok(())
    });
    l.run_after(args, &Interrupt::default(), crash).await;
    std::fs::remove_dir_all(l.data()).unwrap();
    std::fs::rename(&left, l.data()).unwrap();
}

/// Whatever a crash left is known to be of the project it was, once somebody else has the id.
#[tokio::test]
async fn after_a_crash_somebody_else_takes_the_id() {
    for (replace, at) in cases() {
        let (l, _, args) = machine(replace).await;
        crash(&l, args, at).await;
        let what = format!("{replace} {at:?}");
        l.start();
        let kept = replace && matches!(at, Step::Kept | Step::Noted | Step::Placed);
        assert_eq!(
            l.places(P).own.join("owner.json").exists(),
            !matches!(at, Step::Fetched | Step::Forgot),
            "{what}"
        );
        l.register_again();
        l.make_disk(P, b"the new project's");
        assert_eq!(l.kept(P).len(), usize::from(kept), "{what}");
        assert!(!l.names_kept().await, "{what}");
        l.start();
        assert!(!l.places(P).own.exists(), "{what}");
        assert_eq!(std::fs::read(l.disk(P)).unwrap(), b"the new project's");
    }
}

#[tokio::test]
async fn after_a_crash_a_rerun_finishes() {
    for (replace, at) in cases() {
        let (l, p, args) = machine(replace).await;
        crash(&l, args, at).await;
        let what = format!("{replace} {at:?}");
        // The old or the new, whole, and never a new one with an app that remembers the old.
        let placed = at == Step::Placed;
        assert!(l.staging().exists(), "{what}");
        match std::fs::read(l.disk(P)) {
            Ok(d) if placed => assert!(d == p, "{what}"),
            Ok(d) => assert!(replace && d == OLD, "{what}"),
            Err(_) => assert!(!replace && !placed, "{what}"),
        }
        assert_eq!(l.mark(P).is_some(), placed, "{what}");
        assert!(!placed || !l.remembers(P), "{what}");
        // Whatever is run next, if only to look, the opened copy goes. A second name of the disk in
        // use is no disk of before.
        assert_eq!(l.names_kept().await, replace && placed, "{what}");
        assert!(!l.staging().exists(), "{what}");
        // As a second signal says: without --replace first.
        let r = l.run(&NEWEST).await;
        if replace && !placed {
            assert!(r.err.contains("has a disk here"), "{what}: {}", r.err);
            l.done(&REPLACE).await;
        } else {
            assert_eq!(r.code, 0, "{what}: {}", r.err);
        }
        l.assert_placed(P, &p, &l.copies(P)[0]);
        assert_eq!(l.kept(P).len(), usize::from(replace), "{what}");
        assert!(l.kept(P).iter().all(|k| k == OLD), "{what}");
    }
}

#[tokio::test]
async fn a_signal_cleans_up_or_waits() {
    let (l, p, _) = machine(true).await;
    let was = l.files();
    let stop = Rc::new(Interrupt::default());
    let said = Rc::new(RefCell::new(Vec::new()));
    let (s, to, staging) = (stop.clone(), said.clone(), l.staging());
    let fetched = Box::new(move |_| {
        assert!(staging.join("disk.img").exists());
        assert_eq!(s.hit(&mut *to.borrow_mut(), || 7), Some(7));
        assert!(!staging.exists());
        bail!("the process ended")
    });
    l.run_after(&REPLACE, &stop, fetched).await;
    let want = format!("\nStopped.\n{}\n", not_placed(P, false));
    assert_eq!(String::from_utf8(said.take()).unwrap(), want);
    assert!(l.files() == was);

    // From then on it finishes first; a second one ends it halfway.
    let stop = Rc::new(Interrupt::default());
    let (s, to) = (stop.clone(), said.clone());
    let placing = Box::new(move |at| {
        if at == Step::Forgot {
            assert_eq!(s.hit(&mut Vec::new(), || 7), None);
            assert_eq!(s.hit(&mut *to.borrow_mut(), || 7), Some(7));
        }
        Ok(())
    });
    let r = l.run_after(&REPLACE, &stop, placing).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let halfway = String::from_utf8(said.take()).unwrap();
    assert!(halfway.contains("Stopped halfway"), "{halfway}");
    l.assert_placed(P, &p, &l.copies(P)[0]);
}

/// Told to stop while one is put in place, `--all` ends after it and says what is left.
#[tokio::test]
async fn a_signal_between_two_disks() {
    let (l, _, other) = lost().await;
    let stop = Rc::new(Interrupt::default());
    let s = stop.clone();
    let placing = Box::new(move |at| {
        if at == Step::Noted {
            assert_eq!(s.hit(&mut Vec::new(), || 7), None);
        }
        Ok(())
    });
    let r = l.run_after(&["--all"], &stop, placing).await;
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("stopped as told, after 1 of 2 projects"),
        "{}",
        r.err
    );
    l.assert_placed(OTHER, &other, &l.copies(OTHER)[0]);
    assert!(!l.disk(P).exists());
}

/// What came to have the disk's name meanwhile is not replaced, as nobody agreed to that.
#[tokio::test]
async fn a_disk_that_came_meanwhile() {
    let (l, ..) = machine(false).await;
    let disk = l.disk(P);
    let comes = Box::new(move |s| {
        if s == Step::Noted {
            std::fs::write(&disk, b"came meanwhile")?;
        }
        Ok(())
    });
    let r = l.run_after(&NEWEST, &Interrupt::default(), comes).await;
    assert!(r.err.contains("putting the disk at"), "{}", r.err);
    assert_eq!(r.code, 1);
    let left: Vec<_> = l.files().into_values().collect();
    assert!(left == [b"came meanwhile"]);
}
