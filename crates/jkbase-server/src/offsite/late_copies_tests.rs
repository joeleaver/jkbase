//! Which projects are late, since when, and how often that is said. Times are passed in; the
//! rows' own are the clock's, so each test counts from what the catalogue holds.

use super::*;
use crate::offsite::files_copy::tests::{backdated, copy_rig};
use crate::offsite::files_send::tests::{PROJECT, Rig, TENANT, rig};
use jkbase_control::store::CopySchedule;

const HOUR: u64 = 60 * 60;

/// The rig's project's live Files item.
fn item(r: &Rig) -> (ItemId, BackupItem) {
    let project = r.control.get_project(PROJECT).unwrap().unwrap();
    files_item(&r.control, &project).unwrap().expect("noted")
}

fn late_ids(control: &Store, now: u64) -> Vec<String> {
    let late = late_copies(control, now).unwrap();
    late.into_iter().map(|l| l.project_id).collect()
}

/// A project never copied, nor ever reached by a turn, is late two days after it was first
/// noted. Noting it again, as every round and restart does, doesn't start the count anew, and
/// whoever starts with no memory of reports still reports it.
#[tokio::test]
async fn a_project_never_copied_is_late_two_days_after_it_was_due() {
    let r = rig().await;
    note_due(&r.control, &r.svc).await.unwrap();
    let (id, noted) = item(&r);
    let due = noted.created_unix;
    // Past the second the row was made in: a new one would show.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    note_due(&r.control, &r.svc).await.unwrap();
    assert_eq!(item(&r), (id, noted));

    assert!(late_ids(&r.control, due + LATE_AFTER_SECS - 1).is_empty());
    let now = due + LATE_AFTER_SECS;
    let want = LateCopy {
        project_id: PROJECT.into(),
        item: id,
        last_unix: None,
        since_unix: due,
        out_of_time: None,
    };
    for _restart in 0..2 {
        let late = late_copies(&r.control, now).unwrap();
        let reported = LateReports::default().report(late, now);
        assert_eq!(reported, std::slice::from_ref(&want));
    }
}

/// A finished nightly copy is good for two days, whenever its data was taken; an hourly one
/// changes nothing.
#[tokio::test]
async fn only_a_nightly_copy_resets_the_count() {
    let c = copy_rig(true).await;
    note_due(&c.r.control, &c.r.svc).await.unwrap();
    let (id, noted) = item(&c.r);
    assert_eq!(c.item(), id, "a copy starts");
    backdated(&c, &id, "r/h", 0, CopySchedule::Hourly);
    let late = late_copies(&c.r.control, noted.created_unix + LATE_AFTER_SECS).unwrap();
    assert_eq!(late.len(), 1, "an hourly copy is none");
    assert_eq!(late[0].last_unix, None);

    backdated(&c, &id, "r/n", 20 * HOUR, CopySchedule::Nightly);
    let copies = c.copies();
    let nightly = copies.iter().find(|c| c.schedule == CopySchedule::Nightly);
    let sent = nightly.unwrap().sent_unix;
    assert!(late_ids(&c.r.control, sent + LATE_AFTER_SECS - 1).is_empty());
    let late = late_copies(&c.r.control, sent + LATE_AFTER_SECS).unwrap();
    assert_eq!((late[0].last_unix, late[0].since_unix), (Some(sent), sent));
}

/// Nothing to copy, or nobody's any more, is not late; a slug registered again counts from its
/// own start. An empty object store is copied, so it counts.
#[tokio::test]
async fn only_live_projects_with_an_object_store_are_late() {
    let r = rig().await;
    drop(r.project("empty", TENANT).await);
    r.add_project("bare", TENANT);
    note_due(&r.control, &r.svc).await.unwrap();
    assert!(r.control.list_backup_items("bare").unwrap().is_empty());
    let old = item(&r).0;
    let now = item(&r).1.created_unix + 10 * LATE_AFTER_SECS;
    let mut late = late_ids(&r.control, now);
    late.sort_unstable();
    assert_eq!(late, ["empty", PROJECT]);

    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    note_due(&r.control, &r.svc).await.unwrap(); // its root is still there
    assert_eq!(late_ids(&r.control, now), ["empty"]);
    assert!(r.control.clear_project_tombstone(PROJECT).unwrap());
    r.add_project(PROJECT, "z-new");
    assert_eq!(late_ids(&r.control, now), ["empty"], "not noted yet");
    note_due(&r.control, &r.svc).await.unwrap();
    assert_ne!(item(&r).0, old);
}

/// The clock was a month ahead, then set right: what it dated then hides no late copy. A project
/// whose every time is to come is late at once; one with a copy, or a start, from before counts
/// from that.
#[tokio::test]
async fn times_still_to_come_hide_no_late_copy() {
    let month = 30 * 24 * HOUR;
    let c = copy_rig(true).await;
    note_due(&c.r.control, &c.r.svc).await.unwrap();
    let (id, noted) = item(&c.r);
    let (ahead, right) = (noted.created_unix, noted.created_unix - month);
    assert_eq!(late_ids(&c.r.control, right), [PROJECT]);
    assert!(
        late_ids(&c.r.control, ahead - 60).is_empty(),
        "within slack"
    );

    // Its data taken an hour before the clock went wrong, its end after.
    assert_eq!(c.item(), id, "a copy starts");
    backdated(&c, &id, "r/across", month + HOUR, CopySchedule::Nightly);
    let taken = c.copies()[0].taken_unix;
    assert!(late_ids(&c.r.control, right).is_empty());
    let late = late_copies(&c.r.control, taken + LATE_AFTER_SECS).unwrap();
    assert_eq!(
        (late[0].last_unix, late[0].since_unix),
        (Some(taken), taken)
    );

    // Both of the next one's to come: the one before still counts, as of its own time.
    backdated(&c, &id, "r/ahead", 0, CopySchedule::Nightly);
    let late = late_copies(&c.r.control, taken + LATE_AFTER_SECS).unwrap();
    assert_eq!(late[0].since_unix, taken);
}

/// A row that was made for the slug's next incarnation is not the deleted project's.
#[tokio::test]
async fn an_item_is_its_incarnations_alone() {
    let r = rig().await;
    let old = r.control.get_project(PROJECT).unwrap().unwrap();
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    assert!(r.control.clear_project_tombstone(PROJECT).unwrap());
    r.add_project(PROJECT, TENANT);
    note_due(&r.control, &r.svc).await.unwrap();
    item(&r);
    assert_eq!(files_item(&r.control, &old).unwrap(), None);
}

/// Projects made and deleted before any copy started cost no upload to say they are gone.
#[tokio::test]
async fn a_project_deleted_before_its_first_copy_needs_no_retire_note() {
    let r = rig().await;
    for id in ["a1", "a2"] {
        drop(r.project(id, TENANT).await);
    }
    note_due(&r.control, &r.svc).await.unwrap();
    for id in ["a1", "a2"] {
        assert_eq!(r.control.list_backup_items(id).unwrap().len(), 1);
        r.control.tombstone_project(id).unwrap().unwrap();
        assert!(r.control.list_backup_items(id).unwrap().is_empty());
    }
    assert!(r.control.pending_retire_notes().unwrap().is_empty());
}

/// Each late project is reported about once a day, by itself; one that caught up and is late
/// again, at once. A clock set back silences nothing for longer than that.
#[test]
fn a_late_project_is_reported_once_a_day() {
    let late = |id: &str, item| LateCopy {
        project_id: id.into(),
        item,
        last_unix: None,
        since_unix: 0,
        out_of_time: None,
    };
    let (a, b) = (late("a", ItemId::random()), late("b", ItemId::random()));
    let mut reports = LateReports::default();
    let t = 100 * 24 * HOUR;
    let one = || vec![a.clone()];
    let both = || vec![a.clone(), b.clone()];
    assert_eq!(reports.report(one(), t), one());
    assert_eq!(reports.report(both(), t + HOUR), std::slice::from_ref(&b));
    assert!(reports.report(both(), t + 24 * HOUR - 1).is_empty());
    assert_eq!(reports.report(both(), t + 24 * HOUR), one());
    assert_eq!(
        reports.report(both(), t + 25 * HOUR),
        std::slice::from_ref(&b)
    );

    assert!(reports.report(vec![], t + 26 * HOUR).is_empty());
    assert_eq!(reports.report(one(), t + 27 * HOUR), one());
    assert_eq!(reports.report(one(), t - 24 * HOUR), one(), "set back");
}
