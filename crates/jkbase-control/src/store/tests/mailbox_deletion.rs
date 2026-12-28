//! The numbers of a mailbox's deletions, which its account in the VM is marked with.

use super::mailboxes::{FREE, NOW, mbx, two};
use super::*;
use crate::store::test_support::by;

#[test]
fn each_deletion_has_a_higher_number_and_the_last_one_undone_is_kept() {
    let (_d, s) = two();
    let jo = "jo@a.example";
    let add = |address| s.add_mailbox("a", by("t1"), address, None, FREE, NOW);
    let delete = |now| {
        let done = s.delete_mailbox("a", by("t1"), jo, now);
        done.unwrap().unwrap().deletion()
    };
    let restore = |now| {
        let done = s.restore_mailbox("a", by("t1"), jo, now);
        done.unwrap().unwrap().deletion()
    };
    assert_eq!(add(jo).unwrap().unwrap().deletion(), 0);
    assert_eq!(delete(NOW), NOW);
    assert_eq!(delete(NOW + 1), NOW, "the same one");
    // Its role addresses go to another, and that is no new deletion.
    add("al@a.example").unwrap().unwrap();
    let row = || {
        let rows = s.list_mailboxes("a").unwrap().unwrap();
        rows.into_iter().find(|m| m.address == jo).unwrap()
    };
    assert_eq!(row().deletion(), NOW);
    assert_eq!(restore(NOW + 5), NOW);
    // In the same second, and with a clock that was put back.
    assert_eq!(delete(NOW), NOW + 1);
    assert_eq!(restore(NOW), NOW + 1);
    assert_eq!(delete(NOW - 9), NOW + 2);

    let id = mbx(&s, "a");
    let m = row();
    assert_eq!(s.purged_deletion(&id, &m.id).unwrap(), None);
    let due = s
        .mailbox_plane("a")
        .unwrap()
        .unwrap()
        .purge_unix(&m)
        .unwrap();
    let purged = s.purge_mailbox(&id, &m.id, due).unwrap();
    assert_eq!(purged, MailboxPurge::Done);
    assert_eq!(s.purged_deletion(&id, &m.id).unwrap(), Some(NOW + 2));
    // Not of a mailbox that only went with its plane.
    s.delete_mailbox_plane("a", due).unwrap();
    assert!(s.mailbox_purged(&id, "another").unwrap());
    assert_eq!(s.purged_deletion(&id, "another").unwrap(), None);
}
