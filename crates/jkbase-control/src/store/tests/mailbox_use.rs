//! What a mail VM says its mailboxes use.

use super::mailboxes::{FREE, NOW, mbx, two};
use super::*;
use crate::store::test_support::by;

fn add(s: &Store, project: &str, tenant: &str, address: &str) -> Mailbox {
    s.add_mailbox(project, by(tenant), address, None, FREE, NOW)
        .unwrap()
        .unwrap()
}

fn says(id: &str, used_bytes: u64, queued_bytes: u64) -> MailboxUse {
    MailboxUse {
        mailbox_id: id.into(),
        used_bytes,
        queued_bytes,
    }
}

fn row(s: &Store, project: &str) -> Mailbox {
    s.list_mailboxes(project).unwrap().unwrap().remove(0)
}

#[test]
fn the_vms_word_is_cut_short_and_changes_nothing_else() {
    let (_d, s) = two();
    let jo = add(&s, "a", "t1", "jo@a.example");
    let bo = add(&s, "b", "t2", "bo@b.example");
    let a = mbx(&s, "a");
    s.mailbox_applied(&a, &jo.id, jo.revision, "7").unwrap();
    let before = row(&s, "a");
    // Not its own, and none at all.
    let uses = [says(&jo.id, 5, 6), says(&bo.id, 7, 7), says("mb-0", 8, 8)];
    s.note_mailbox_use(&a, &uses, NOW + 9).unwrap();
    let noted = Mailbox {
        used_bytes: 5,
        queued_bytes: 6,
        used_unix: Some(NOW + 9),
        ..before
    };
    assert_eq!(row(&s, "a"), noted);
    assert!(!noted.pending());
    assert_eq!(row(&s, "b"), bo, "another customer's");

    s.note_mailbox_use(&a, &[says(&jo.id, u64::MAX, u64::MAX)], NOW)
        .unwrap();
    let most = 2 * Store::MAX_MAILBOX_QUOTA;
    let m = row(&s, "a");
    assert_eq!((m.used_bytes, m.queued_bytes), (most, most));
    s.note_mailbox_use(&a, &[], NOW).unwrap();
    assert_eq!(row(&s, "a"), m);
}

#[test]
fn a_newer_builds_row_is_passed_over_and_holds_up_no_other() {
    let (_d, s) = two();
    let al = add(&s, "a", "t1", "al@a.example");
    let jo = add(&s, "a", "t1", "jo@a.example");
    let a = mbx(&s, "a");
    let mut newer = serde_json::to_value(&al).unwrap();
    newer["state"] = "migrating".into();
    let newer = newer.to_string().into_bytes();
    let key = format!("{a}|al@a.example");
    let txn = s.db.begin_write().unwrap();
    txn.open_table(MAILBOXES)
        .unwrap()
        .insert(key.as_str(), newer.as_slice())
        .unwrap();
    txn.commit().unwrap();
    s.note_mailbox_use(&a, &[says(&al.id, 1, 1), says(&jo.id, 2, 3)], NOW)
        .unwrap();
    let t = s.db.begin_read().unwrap().open_table(MAILBOXES).unwrap();
    assert_eq!(t.get(key.as_str()).unwrap().unwrap().value(), newer);
    let rows = s.list_mailboxes("a").unwrap().unwrap();
    let jo = rows.iter().find(|m| m.id == jo.id).unwrap();
    assert_eq!((jo.used_bytes, jo.queued_bytes), (2, 3));
}
