//! Which projects' files have waited too long, how often that is said, and what their owner is
//! told meanwhile. Times are passed in; the rows' own are the clock's.

use super::*;
use crate::offsite::files_send::tests::{PROJECT, Rig, TENANT, rig};
use crate::offsite::late_copies::note_due;
use jkbase_common::backup::{FilesWaiting, LastCopy, WaitingWhy};
use jkbase_control::api::{FilesBackup, ObjectStoreHooks, WaitingRefused};
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::StorageClass::Standard;

fn due(r: &Rig, id: &str) -> u64 {
    let project = r.control.get_project(id).unwrap().unwrap();
    files_item(&r.control, &project)
        .unwrap()
        .unwrap()
        .1
        .created_unix
}

async fn told(r: &Rig, id: &str) -> Option<FilesWaiting> {
    said(r, id).await.map(|f| f.files)
}

async fn said(r: &Rig, id: &str) -> Option<FilesBackup> {
    r.svc.backup_files(id).await.unwrap()
}

/// Two days after a project's files began to wait they are reported, once a day, and after a
/// restart; one that can't be read hides no other, and those with none waiting aren't.
#[tokio::test]
async fn files_waiting_two_days_are_reported_daily() {
    let r = rig().await;
    drop(r.project("empty", TENANT).await);
    drop(r.project("broken", TENANT).await);
    r.add_project("bare", TENANT);
    r.put("a\n\x1b[31m", b"alpha", Standard).await;
    r.put("b", b"be", Standard).await;
    note_due(&r.control, &r.svc).await.unwrap();
    std::fs::write(r.data_dir().join("objectstore/broken/index.redb"), "junk").unwrap();

    let since = r.store.waiting_files().await.unwrap().since_unix.unwrap();
    let from = since.max(due(&r, PROJECT));
    let mut reports = WaitingReports::default();
    let early = from.min(since) + LATE_AFTER_SECS - 1;
    assert!(reports.report(&r.control, &r.svc, early).await.is_empty());
    let mut reports = WaitingReports::default();
    let now = from + LATE_AFTER_SECS + 60;
    let got = reports.report(&r.control, &r.svc, now).await;
    let want = OverdueFiles {
        files: 2,
        bytes: 7,
        since_unix: Some(since),
        all_read: true,
    };
    assert_eq!(got, [(PROJECT.to_string(), want)]);
    let mut again = async |at| reports.report(&r.control, &r.svc, at).await.len();
    assert_eq!(again(now + REPORT_EVERY_SECS - 1).await, 0);
    assert_eq!(again(now + REPORT_EVERY_SECS).await, 1);
    // The clock set right by a month silences nothing: every time is now to come.
    assert_eq!(again(now - 30 * REPORT_EVERY_SECS).await, 1);
    let mut restarted = WaitingReports::default();
    assert_eq!(restarted.report(&r.control, &r.svc, now).await.len(), 1);
}

/// Files older than the project's first due copy count from that: backups turned on for a
/// store long in use don't report all of it at once. A project not noted yet, or gone, has none.
#[tokio::test]
async fn a_project_counts_from_when_its_first_copy_was_due() {
    let r = rig().await;
    r.put("a", b"alpha", Standard).await;
    let now = super::super::now_unix() + 10 * LATE_AFTER_SECS;
    let mut fresh = WaitingReports::default();
    assert!(
        fresh.report(&r.control, &r.svc, now).await.is_empty(),
        "not noted"
    );
    // Their stamps are whole seconds: the wait's must be the older one.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    note_due(&r.control, &r.svc).await.unwrap();
    let since = r.store.waiting_files().await.unwrap().since_unix.unwrap();
    assert!(since < due(&r, PROJECT));
    let project = r.control.get_project(PROJECT).unwrap().unwrap();
    let at = due(&r, PROJECT) + LATE_AFTER_SECS;
    let found = overdue_files(&r.control, &r.svc, &project, at - 1, 9).await;
    assert_eq!(found.unwrap(), None);
    let found = overdue_files(&r.control, &r.svc, &project, at + 60, 9).await;
    assert_eq!(found.unwrap().map(|f| f.files), Some(1));
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    let found = overdue_files(&r.control, &r.svc, &project, at + 60, 9).await;
    assert_eq!(found.unwrap(), None);
}

/// The owner is told why files wait, as the last pass found it, and nothing where backups are
/// off. A deleted project's word goes with it.
#[tokio::test]
async fn an_owner_is_told_why_files_wait() {
    let mut r = rig().await;
    r.put("a", b"alpha", Standard).await;
    r.add_project("bare", TENANT);
    assert_eq!(told(&r, PROJECT).await, None, "backups are off");
    assert!(!r.svc.backup_waiting(PROJECT, None, 9).await.unwrap().on);

    r.svc.backups_on();
    let nothing = |copy| FilesWaiting {
        copy,
        ..FilesWaiting::default()
    };
    assert_eq!(told(&r, "bare").await, Some(nothing(LastCopy::NoStore)));
    assert!(!r.data_dir().join("objectstore/bare").exists());
    let why = async |r: &Rig| told(r, PROJECT).await.unwrap().why;
    assert_eq!(why(&r).await, Some(WaitingWhy::Queued));
    let w = told(&r, PROJECT).await.unwrap();
    assert_eq!((w.files, w.bytes, w.since_unix.is_some()), (1, 5, true));

    r.round().await; // mints the key
    assert_eq!(why(&r).await, Some(WaitingWhy::KeyPending));
    r.confirm_key();
    r.s3.state().refuse_puts = true;
    r.round().await;
    assert_eq!(why(&r).await, Some(WaitingWhy::SendingFailing));
    r.s3.state().refuse_puts = false;
    let mut none = DEFAULT_QUOTA;
    none.storage_bytes_max = 0;
    for id in [PROJECT, "bare"] {
        r.control.set_quota(id, &none).unwrap();
    }
    r.round().await;
    assert_eq!(why(&r).await, Some(WaitingWhy::LimitReached));
    let refused = said(&r, PROJECT).await.unwrap().refused_bytes;
    assert_eq!(refused, Some(jkbase_seal::sealed_len(5).unwrap()));
    r.svc.backups_stopped(true);
    assert_eq!(why(&r).await, Some(WaitingWhy::SendingFailing));
    r.svc.backups_stopped(false);
    r.svc.evict(PROJECT);
    assert_eq!(why(&r).await, Some(WaitingWhy::Queued), "forgotten");

    r.control.set_quota(PROJECT, &DEFAULT_QUOTA).unwrap();
    r.round().await;
    // Sent, but in no copy yet; then in one, until something changes.
    assert_eq!(told(&r, PROJECT).await, Some(nothing(LastCopy::Behind)));
    let (seq, _) = r.store.backup_copy_seq().await.unwrap();
    r.store.record_backup_copied(seq).await.unwrap();
    assert_eq!(told(&r, PROJECT).await, Some(nothing(LastCopy::Current)));
    r.put("b", b"be", Standard).await;
    assert_eq!(told(&r, PROJECT).await.unwrap().copy, LastCopy::Behind);
}

/// Slow-class files are told apart: those still to be moved, which no copy holds, and those in
/// the slow tier. An empty one has nothing to move, and waits to be sent like any other.
#[tokio::test]
async fn slow_files_still_to_move_are_told() {
    use jkbase_objectstore::StorageClass::StandardIa as Slow;
    let r = rig().await;
    r.svc.backups_on();
    r.put("empty", b"", Slow).await;
    let f = told(&r, PROJECT).await.unwrap();
    assert_eq!((f.files, f.slow_pending_files, f.slow_files), (1, 0, 0));
    r.put("slow", b"alpha", Slow).await;
    let f = told(&r, PROJECT).await.unwrap();
    assert_eq!((f.files, f.slow_pending_bytes), (1, 5));
    assert!(f.slow_pending_files > 0 && !f.all_backed_up());
}

/// Too many queued to look at them all, and none of those looked at overdue: that is said, once
/// a day, not taken for none.
#[tokio::test]
async fn a_queue_too_long_to_check_is_said() {
    let r = rig().await;
    note_due(&r.control, &r.svc).await.unwrap();
    // Whole seconds: the files must come later than their project's copy fell due.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    for k in ["a", "b", "c"] {
        r.put(k, b"x", Standard).await;
    }
    let at = due(&r, PROJECT) + LATE_AFTER_SECS;
    let up_to = |max_read| WaitingReports {
        max_read,
        ..WaitingReports::default()
    };
    assert!(up_to(3).report(&r.control, &r.svc, at).await.is_empty());
    let mut reports = up_to(2);
    let got = reports.report(&r.control, &r.svc, at).await;
    let want = OverdueFiles {
        all_read: false,
        ..OverdueFiles::default()
    };
    assert_eq!(got, [(PROJECT.to_string(), want)]);
    let soon = at + REPORT_EVERY_SECS - 1;
    assert!(reports.report(&r.control, &r.svc, soon).await.is_empty());
    let got = reports.report(&r.control, &r.svc, soon + 1).await;
    assert_eq!(got[0].1.files, 2, "overdue by now, and at least");
}

/// The list goes on where a page ended, and a cursor nobody gave is refused, not read past.
#[tokio::test]
async fn an_owner_pages_through_the_files_that_wait() {
    let r = rig().await;
    r.svc.backups_on();
    for k in ["a", "b", "c"] {
        r.put(k, b"x", Standard).await;
    }
    let first = r.svc.backup_waiting(PROJECT, None, 2).await.unwrap();
    let cursor = first.next.clone();
    let rest = r.svc.backup_waiting(PROJECT, cursor.as_deref(), 2).await;
    let rest = rest.unwrap();
    let keys: Vec<_> = [first.files, rest.files].concat();
    let keys: Vec<_> = keys.iter().map(|f| f.key.as_str()).collect();
    assert_eq!(
        (keys, rest.next, rest.on),
        (vec!["a", "b", "c"], None, true)
    );
    let bad = r.svc.backup_waiting(PROJECT, Some("../x"), 2).await;
    assert_eq!(bad.unwrap_err(), WaitingRefused::BadCursor);
}
