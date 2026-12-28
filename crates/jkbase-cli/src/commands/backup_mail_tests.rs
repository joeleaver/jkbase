//! What is said of the mailboxes' copies, state by state.

use super::*;
use jkbase_common::backup::CopyTimes;
use jkbase_common::disk_backup::{DiskAttempt, DiskCopyFailure};

const NOW: u64 = 1_000_000_000;
const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;

fn at(age: u64, checked: bool) -> CopyTimes {
    CopyTimes {
        data_unix: NOW - age,
        finished_unix: NOW - age,
        checked_unix: checked.then_some(NOW - HOUR),
    }
}

fn copied(age: u64) -> MailBackup {
    MailBackup {
        state: State::Copied,
        since_unix: Some(NOW - 90 * DAY),
        last_copy: Some(at(age, false)),
        ..MailBackup::default()
    }
}

/// And never the usual "up to a day", whatever the state.
fn said(m: &MailBackup) -> String {
    let said = lines(m, NOW).join("\n");
    assert!(!said.contains("up to a day"), "{said}");
    said
}

#[track_caller]
fn has(said: &str, all: &[&str], none: &[&str]) {
    for part in all {
        assert!(said.contains(part), "{part:?} isn't in: {said}");
    }
    for part in none {
        assert!(!said.contains(part), "{part:?} is in: {said}");
    }
}

const ALL_LOST: &str = "ALL mail is lost";

#[test]
fn copied_loses_what_came_since_the_last_copy() {
    let fresh = said(&copied(5 * HOUR));
    let since =
        "all mail since that copy (5 hours ago) is lost with it. A new copy is due once a day";
    has(
        &fresh,
        &["last copy as of 5 hours ago (not checked yet)", since],
        &[ALL_LOST, "LATE"],
    );
}

#[test]
fn an_old_copy_loses_days_and_is_late() {
    let mut m = copied(5 * DAY);
    m.late = true;
    has(
        &said(&m),
        &["all mail since that copy (5 days ago) is lost", "LATE"],
        &[],
    );
}

#[test]
fn without_a_copy_all_is_lost() {
    let mut m = copied(0);
    (m.state, m.last_copy) = (State::NoCopy, None);
    has(
        &said(&m),
        &["NO good copy yet, first due 90 days ago", ALL_LOST],
        &["since", "once a day", "checked"],
    );
    m.newer_copy_bad = true;
    has(
        &said(&m),
        &["NEWEST copy was checked and found bad", ALL_LOST],
        &[],
    );
}

#[test]
fn off_loses_all_or_what_came_since() {
    let mut m = copied(5 * DAY);
    m.state = State::Off;
    m.late = true;
    has(
        &said(&m),
        &[
            "OFF; last copy as of 5 days ago",
            "since that copy (5 days ago)",
        ],
        &["once a day", "LATE"],
    );
    m.last_copy = None;
    has(
        &said(&m),
        &["OFF; there is none", ALL_LOST],
        &["once a day", "LATE"],
    );
}

#[test]
fn too_big_makes_no_new_copies() {
    let mut m = copied(5 * DAY);
    m.state = State::TooBig;
    has(
        &said(&m),
        &[
            "TOO BIG",
            "no new copy is made",
            "since that copy (5 days ago)",
        ],
        &["once a day"],
    );
    m.last_copy = None;
    has(
        &said(&m),
        &["TOO BIG", "there is none", ALL_LOST],
        &["once a day"],
    );
}

/// A restore that takes long: what there is stays true, and after two days it is late.
#[test]
fn on_hold_makes_no_new_copies() {
    let mut m = copied(5 * DAY);
    (m.state, m.late) = (State::OnHold, true);
    has(
        &said(&m),
        &[
            "ON HOLD: no new copy is made until",
            "last copy as of 5 days ago",
            "since that copy (5 days ago)",
            "LATE",
        ],
        &["once a day"],
    );
    m.last_copy = None;
    has(
        &said(&m),
        &["ON HOLD", "there is none", ALL_LOST],
        &["once a day"],
    );
}

#[test]
fn unreadable_promises_nothing() {
    let m = MailBackup {
        state: State::Unreadable,
        ..MailBackup::default()
    };
    has(
        &said(&m),
        &["can't read its own records", "can't be told"],
        &["once a day", "NO copy"],
    );
}

#[test]
fn a_newer_servers_state_is_not_guessed_at() {
    let mut m = copied(5 * HOUR);
    m.state = State::Unknown;
    has(
        &said(&m),
        &["doesn't know", "since that copy (5 hours ago)"],
        &["once a day"],
    );
}

/// Copied, checked and how far are told apart, in the words the server names.
#[test]
fn a_check_is_never_just_good() {
    let mut m = copied(5 * HOUR);
    has(
        &said(&m),
        &["No copy was checked yet", "if none can, all mail is lost"],
        &["good"],
    );
    let checked = CheckedCopy {
        copy: at(5 * HOUR, true),
        read: vec!["mail".into()],
        newest_may_be_missing: None,
    };
    (m.last_copy, m.last_checked) = (Some(checked.copy), Some(checked));
    let how = "Checked 1 hour ago: the copy as of 5 hours ago. Looked through in it: letters; not \
               checked: calendars, contacts, files. Of many letters perhaps only a sample was opened";
    has(
        &said(&m),
        &["(checked)", how, "isn't known"],
        &["good", "The last copy isn't checked"],
    );
    m.last_checked.as_mut().unwrap().newest_may_be_missing = Some(true);
    has(&said(&m), &["may be missing from it, amount unknown"], &[]);
    let c = m.last_checked.as_mut().unwrap();
    c.newest_may_be_missing = Some(false);
    c.read
        .extend(["calendars", "contacts", "files", "tasks"].map(String::from));
    has(
        &said(&m),
        &[
            "letters, calendars, contacts, files, tasks",
            "Of many letters and files perhaps only a sample",
        ],
        &["newest changes", "not checked"],
    );
}

#[test]
fn an_unchecked_copy_falls_back_to_the_checked_one() {
    let mut m = copied(5 * HOUR);
    m.last_checked = Some(CheckedCopy {
        copy: at(3 * DAY, true),
        read: vec!["mail".into()],
        newest_may_be_missing: Some(false),
    });
    has(
        &said(&m),
        &[
            "since that copy (5 hours ago)",
            "all mail since the checked one (3 days ago) is lost",
        ],
        &[],
    );
}

#[test]
fn a_failed_try_is_said_a_good_one_is_not() {
    let mut m = copied(5 * HOUR);
    let mut last = DiskAttempt {
        at_unix: NOW - HOUR,
        failed: Some(DiskCopyFailure::Other),
    };
    m.last_attempt = Some(last);
    has(
        &said(&m),
        &["The last try, 1 hour ago, failed: the server couldn't make the copy"],
        &[],
    );
    last.failed = None;
    m.last_attempt = Some(last);
    has(&said(&m), &[], &["last try"]);
}
