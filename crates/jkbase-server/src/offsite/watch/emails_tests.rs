//! A deletion found again every day, as the keeper can't save that it has told of it.

use super::super::tests::{Bench, DAY, bench, report};
use super::*;

/// The keeper's words (its growth.rs), on day `day`.
fn email(day: u64, items: u64, mib: &str, named: &[&str]) -> Email {
    let mut body = format!(
        "On 2026-01-{day:02} the backup keeper found much more than usual newly due to be deleted:\n\n\
         - {items} of 20 items, and {mib} MiB of 100.0 MiB\n- that is over 10% of the items\n\n\
         What changed in the last day doesn't go before 2026-02-{day:02}.\n\nItems that were retired:\n"
    );
    body.extend(named.iter().map(|n| format!("- {n}\n")));
    Email {
        subject: format!("jkbase backups: {items} items, {mib} MiB newly due for deletion"),
        body,
    }
}

fn unsaved() -> Deletion {
    Deletion::Blocked(vec![format!("{UNSAVED}: no space left on device")])
}

impl Bench {
    /// Both reports of the run on `day`, seen one after the other; the second says how it ended.
    /// How many emails are told of then.
    async fn run(&mut self, day: u64, e: Option<Email>, end: Deletion) -> usize {
        let now = self.now + day * DAY;
        let mut r = report(2 * day + 1, now);
        r.kept = Some(Default::default());
        r.large_deletion = e;
        self.leave(&r);
        self.look(now).await;
        r.seq += 1;
        r.deletion = end;
        self.leave(&r);
        self.look(now).await.large_deletions.len()
    }
}

/// Dated anew and with a little more each day: told once, for three days, however long it lasts, and
/// also when the notes are saved at last. The same words after that are another deletion.
#[tokio::test]
async fn a_deletion_found_again_with_notes_unsaved_is_told_once() {
    let mut b = bench().await;
    for (day, mib) in ["30.0", "30.4", "31.0", "31.0", "33.9"]
        .into_iter()
        .enumerate()
    {
        let day = day as u64;
        let told = b.run(day, Some(email(day + 1, 3, mib, &["a", "b"])), unsaved());
        assert_eq!(told.await, usize::from(day < 3), "{day}");
    }
    let last = || Some(email(6, 3, "34.0", &["a", "b"]));
    assert_eq!(b.run(5, last(), Deletion::On).await, 0);
    assert_eq!(b.run(6, last(), Deletion::On).await, 1);
}

/// What came on top is told: other items, or bytes that are a large deletion by themselves.
#[tokio::test]
async fn more_deleted_while_notes_are_unsaved_is_told() {
    let mut b = bench().await;
    let day0 = email(1, 3, "30.0", &["a", "b", "c"]);
    assert_eq!(b.run(0, Some(day0), unsaved()).await, 1);
    let other = email(2, 3, "30.0", &["a", "b", "d"]);
    assert_eq!(b.run(1, Some(other), unsaved()).await, 2);
    let large = email(3, 3, "40.1", &["a", "b", "d"]);
    assert_eq!(b.run(2, Some(large), unsaved()).await, 3);
}

/// Notes saved on a day whose listing was cut short don't hold the count: it is found again after.
#[tokio::test]
async fn a_day_without_a_count_changes_nothing() {
    let mut b = bench().await;
    let same = |day| Some(email(day, 3, "30.0", &["a"]));
    b.run(0, same(1), unsaved()).await;
    let now = b.now + DAY;
    b.leave(&report(3, now));
    b.look(now).await;
    assert_eq!(b.run(2, same(3), Deletion::On).await, 1);
}

/// With deletion off the reason is among the keeper's alerts.
#[test]
fn unsaved_notes_are_seen_wherever_they_are_told() {
    let mut r = report(1, 1);
    assert!(!says_unsaved(&r));
    r.alerts = vec![Alert::Keeper {
        message: format!("nothing was deleted: {UNSAVED}: x"),
    }];
    assert!(says_unsaved(&r));
    r.alerts.clear();
    r.deletion = unsaved();
    assert!(says_unsaved(&r));
}

/// The words read here are the keeper's: if it words them otherwise, this must follow.
#[test]
fn the_keeper_still_says_it_in_these_words() {
    fn read(dir: &std::path::Path, all: &mut String) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read(&path, all);
            } else {
                all.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let keeper = concat!(env!("CARGO_MANIFEST_DIR"), "/../jkbase-keeper/src");
    let mut all = String::new();
    read(std::path::Path::new(keeper), &mut all);
    let line = "- {} of {} items, and {} of {}\\n";
    for words in [UNSAVED, NAMED, line, "\"{}.{} MiB\""] {
        assert!(all.contains(words), "{words}");
    }
}
