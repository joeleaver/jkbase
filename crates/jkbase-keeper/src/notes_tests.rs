use super::*;
use crate::view::DAY;

const NOW: u64 = 20_000 * DAY;

fn copy(n: u32) -> CopyName {
    CopyName {
        record: format!("r/{n}"),
        version_id: "v".into(),
    }
}

fn some() -> Notes {
    let mut n = Notes::lost();
    n.rebuilding = false;
    n.seq = 7;
    n.tried.insert(Subject::ControlStore, 5);
    let checked = |good| Checked {
        good,
        unix: NOW,
        why: None,
        newest_may_be_missing: false,
        whole_store: false,
    };
    n.record(Subject::ControlStore, &copy(1), checked(true));
    n.record(Subject::ControlStore, &copy(2), checked(false));
    n
}

#[test]
fn notes_come_back_as_written() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    let (n, why) = store.load(true).unwrap();
    assert!(n.rebuilding && why.is_some());
    store.save(&some()).unwrap();
    assert_eq!(store.load(true).unwrap(), (some(), None));
    let b = Baseline {
        parts: vec![([1; 16], 5), ([10; 16], u64::MAX)],
        mains: [(Subject::ControlStore, 9)].into(),
    };
    assert!(store.load_baseline().unwrap().is_none());
    store.save_baseline(&b).unwrap();
    assert_eq!(store.load_baseline().unwrap(), Some(b));
    std::fs::write(d.path().join("baseline"), "torn").unwrap();
    assert!(store.load_baseline().unwrap().is_none());
}

/// Cut short anywhere, or one bit changed anywhere: lost, never other facts.
#[test]
fn damaged_notes_are_lost_notes() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    store.save(&some()).unwrap();
    let path = d.path().join("notes");
    let whole = std::fs::read(&path).unwrap();
    for at in (0..whole.len()).step_by(7) {
        let mut flipped = whole.clone();
        flipped[at] ^= 1;
        for bytes in [&whole[..at], &flipped] {
            std::fs::write(&path, bytes).unwrap();
            let (n, why) = store.load(false).unwrap();
            assert_eq!(n, Notes::lost());
            assert!(why.is_some() && path.exists());
        }
    }
    store.load(true).unwrap();
    assert!(!path.exists() && d.path().join("notes.damaged").exists());
}

/// A file that can't be read at all is an error, not lost notes: tomorrow it may be readable.
#[test]
fn unreadable_notes_stop_the_run() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("notes")).unwrap();
    assert!(Store::new(d.path()).load(true).is_err());
}

#[test]
fn a_verdict_replaces_the_last_but_once_good_is_remembered() {
    let mut n = some();
    let bad = Checked {
        good: false,
        unix: NOW,
        why: Some("x".into()),
        newest_may_be_missing: false,
        whole_store: false,
    };
    n.record(Subject::ControlStore, &copy(1), bad);
    let known = n.verdicts()[&copy(1)];
    assert_eq!((known.good, known.ever_good), (Some(false), true));
}

#[test]
fn a_part_is_fresh_for_most_of_a_year() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    let (early, late) = ([255; 16], [0; 16]);
    let mut log = store.parts(NOW).unwrap();
    log.add(early, early).unwrap();
    log.add(late, late).unwrap();
    assert!(log.is_fresh(&early) && !log.is_fresh(&[1; 16]));
    // A torn last entry is dropped, and what follows it still reads.
    drop(log);
    let path = d.path().join("parts");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(&[9; 11]);
    std::fs::write(&path, bytes).unwrap();
    let mut log = store.parts(NOW + DAY).unwrap();
    log.add([3; 16], [3; 16]).unwrap();
    let fresh = |days: u64| {
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&path, copy.path().join("parts")).unwrap();
        let log = Store::new(copy.path()).parts(NOW + days * DAY).unwrap();
        [early, late, [3; 16]].map(|p| log.is_fresh(&p))
    };
    assert_eq!(fresh(1), [true; 3]);
    assert_eq!(fresh(304), [true; 3]);
    assert_eq!(fresh(310), [false, true, true]);
    assert_eq!(fresh(364), [false, true, true]);
    assert_eq!(fresh(366), [false; 3]);
    // Read "tomorrow": the clock was wrong when it was written.
    assert_eq!(fresh(0), [true, true, false]);
}

#[test]
fn a_copy_that_went_while_locked_is_remembered_until_the_lock_ends() {
    let mut n = some();
    let listed = [(copy(1), NOW + 10 * DAY), (copy(2), NOW + DAY)].into();
    follow(&mut n, &listed, &[], NOW);
    assert!(n.tried.is_empty());
    assert_eq!(vanished(&n, &listed, NOW), 0);
    let left = [(copy(2), NOW + DAY)].into();
    let later = NOW + 5 * DAY;
    assert_eq!(vanished(&n, &left, later), 1);
    follow(&mut n, &left, &[], later);
    assert_eq!(vanished(&n, &left, later), 1);
    // Its lock over, it may have gone in the ordinary way.
    let later = NOW + 11 * DAY;
    assert_eq!(vanished(&n, &left, later), 0);
    follow(&mut n, &left, &[], later);
    assert!(!n.copies.contains_key(&copy(1)));
}

/// What couldn't be put in place isn't left lying about: on a full disk it is what fills it.
#[test]
fn a_failed_replace_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes");
    std::fs::create_dir(&path).unwrap();
    assert!(replace(&path, 0o600, b"new").is_err());
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(left.len(), 1);
}

#[test]
fn a_check_without_a_verdict_is_remembered_until_one_comes() {
    let copy = CopyName {
        record: "r/1".into(),
        version_id: "v".into(),
    };
    let mut n = Notes::lost();
    n.unsure(&copy, 100, "no room".into());
    n.too_long(&copy, 100);
    n.unsure(&copy, 200, "no memory".into());
    // It isn't forgotten for a later try that failed otherwise.
    assert_eq!(n.copies[&copy].unsure.as_ref().unwrap().too_long, Some(100));
    let u = n.copies[&copy].unsure.clone().unwrap();
    assert_eq!((u.since, u.last, u.why.as_str()), (100, 200, "no memory"));
    let good = Checked {
        good: true,
        unix: 300,
        why: None,
        newest_may_be_missing: false,
        whole_store: false,
    };
    n.record(Subject::ControlStore, &copy, good.clone());
    assert_eq!(n.copies[&copy].unsure, None);
    // What it was found to be stands when a later check comes to nothing.
    n.unsure(&copy, 400, "no room".into());
    assert_eq!(n.copies[&copy].checked, Some(good));

    // Notes from before this was kept.
    let old = r#"{"checked":null,"ever_good":false,"locked_until":7}"#;
    let old: CopyNote = serde_json::from_str(old).unwrap();
    assert_eq!((old.locked_until, old.unsure), (7, None));
    let old: Checked = serde_json::from_str(r#"{"good":true,"unix":3,"why":null}"#).unwrap();
    assert!(!old.newest_may_be_missing && !old.whole_store);
    let old: Unsure = serde_json::from_str(r#"{"since":1,"last":2,"why":"x"}"#).unwrap();
    assert_eq!(old.too_long, None);
}

#[test]
fn the_log_forgets_lost_parts_or_everything() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(d.path());
    let path = d.path().join("parts");
    let (kept, lost) = ([1; 16], [2; 16]);
    let there = [kept].into();
    let one = || store.mark_lost(Some(&there), Some(NOW)).unwrap().0;
    // Nothing is there yet.
    assert!(one().is_empty());
    let write = |id: [u8; 16]| {
        let mut log = store.parts(NOW).unwrap();
        log.add(kept, kept).unwrap();
        log.add(id, lost).unwrap();
    };
    let fresh = || {
        let log = store.parts(NOW).unwrap();
        [kept, lost].map(|p| log.is_fresh(&p))
    };
    write(lost);
    assert!(store.mark_lost(None, Some(NOW)).unwrap().0.is_empty());
    assert_eq!(fresh(), [true, true]);
    assert_eq!(one(), [lost].into());
    assert_eq!(fresh(), [true, false]);
    // It stays marked, whatever a later listing shows, until it is read again under any id.
    assert_eq!(store.mark_lost(None, None).unwrap().0, [lost].into());
    write([3; 16]);
    for _ in 0..2 {
        assert!(store.mark_lost(None, None).unwrap().0.is_empty());
        assert_eq!(fresh(), [true, false]);
    }
    write(lost);
    assert_eq!(fresh(), [true, true]);
    // A log that can't be read may name what was lost.
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("parts", &path).unwrap();
    assert!(store.mark_lost(None, Some(NOW)).is_err());
    let (marked, removed) = store.mark_lost(Some(&there), Some(NOW)).unwrap();
    assert!(marked.is_empty() && removed.is_some());
    assert_eq!(fresh(), [false, false]);
}

/// Longer than a lock runs, also if the clock was wrong the day it was made; and one read too
/// long ago can still be marked.
#[test]
fn a_mark_lasts_forty_days() {
    let later = NOW + 400 * DAY;
    for now in [Some(later), None] {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path());
        store.parts(NOW).unwrap().add([1; 16], [2; 16]).unwrap();
        let marked = |day: u64| {
            store.parts(later + day * DAY).unwrap();
            store.mark_lost(None, None).unwrap().0.len()
        };
        assert_eq!(marked(0), 0);
        store.mark_lost(Some(&HashSet::new()), now).unwrap();
        assert_eq!([0, 39, 40].map(marked), [1, 1, 0]);
    }
}
