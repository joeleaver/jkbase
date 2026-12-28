//! What the steps after a restore note on the plane's row.

use super::mailbox_restore::{held, plane, restore};
use super::mailboxes::NOW;
use super::*;

#[test]
fn a_failure_counts_and_changes_no_state() {
    let (_d, s) = held();
    let before = plane(&s);
    s.note_restore_failure(&before, "one\n", NOW).unwrap();
    let long = "x".repeat(1000);
    s.note_restore_failure(&before, &long, NOW + 9)
        .unwrap()
        .unwrap();
    let f = restore(&s).failure.unwrap();
    assert_eq!((f.first_unix, f.last_unix, f.times), (NOW, NOW + 9, 2));
    assert_eq!(f.why.len(), 300);
    let after = plane(&s);
    assert_eq!(
        (after.state, after.state_seq),
        (before.state, before.state_seq)
    );
    // Over with the hold, and of one that is over nothing is noted.
    let on = s.mail_restore_through(&after, NOW + 10).unwrap().unwrap();
    assert_eq!(on.restore.clone().unwrap().failure, None);
    assert!(s.note_restore_failure(&on, "late", NOW).unwrap().is_none());
    assert!(
        s.note_restore_failure(&before, "late", NOW)
            .unwrap()
            .is_none()
    );
}

#[test]
fn only_a_hold_that_failed_has_its_queue_dropped() {
    let (_d, s) = held();
    let drop = |at, by: &str, now| s.drop_restored_queue("a", at, by, now).unwrap();
    assert_eq!(drop(1, "ann", NOW), QueueDrop::NothingFailed);
    s.note_restore_failure(&plane(&s), "why", NOW).unwrap();
    assert_eq!(drop(2, "ann", NOW), QueueDrop::NotHeld, "another restore");
    assert_eq!(restore(&s).queue_dropped, None);
    assert_eq!(drop(1, "ann", NOW + 1), QueueDrop::Asked(plane(&s).into()));
    // Again: as it was.
    assert_eq!(drop(1, "bob", NOW + 2), QueueDrop::Asked(plane(&s).into()));
    let said = QueueDropped {
        by: "ann".into(),
        asked_unix: NOW + 1,
    };
    assert_eq!(restore(&s).queue_dropped, Some(said.clone()));
    s.mail_restore_through(&plane(&s), NOW + 3).unwrap();
    assert_eq!(
        drop(1, "ann", NOW + 4),
        QueueDrop::NotHeld,
        "letters are new"
    );
    assert_eq!(
        restore(&s).queue_dropped,
        Some(said),
        "the owner is shown it"
    );
    let none = s.drop_restored_queue("nobody", 1, "ann", NOW).unwrap();
    assert_eq!(none, QueueDrop::NotHeld);
}

#[test]
fn parked_letters_are_looked_for_until_none_is_left() {
    let (_d, s) = held();
    assert!(!restore(&s).may_have_parked(), "in the hold nobody clears");
    assert!(s.mail_parked_cleared(&plane(&s), NOW).unwrap().is_none());
    let on = s.mail_restore_through(&plane(&s), NOW).unwrap().unwrap();
    assert!(restore(&s).may_have_parked());
    s.mail_parked_cleared(&on, NOW + 1).unwrap().unwrap();
    assert!(!restore(&s).may_have_parked());
}

/// A row from before these fields reads, and one that doesn't need them is as it was. An older server
/// drops them: then it is looked for parked letters again, not never.
#[test]
fn rows_of_an_older_server_read_and_mean_the_careful_thing() {
    let (_d, s) = held();
    let r = restore(&s);
    let mut row = serde_json::to_value(&r).unwrap();
    for new in ["failure", "queue_dropped", "parked_cleared_unix"] {
        assert!(row.get(new).is_none(), "{new}");
    }
    assert_eq!(serde_json::from_value::<Restore>(row.clone()).unwrap(), r);
    row["through_unix"] = NOW.into();
    let through: Restore = serde_json::from_value(row).unwrap();
    assert!(through.may_have_parked());
}
