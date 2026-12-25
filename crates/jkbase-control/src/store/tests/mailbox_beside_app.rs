//! App mail and a mailbox's in the same tables: neither side takes, changes or cleans up the other's.

use super::mail_inbound::{all, receiver, report};
use super::mailbox_held::{accept, one, ready, reported, rows, target, to};
use super::mailboxes::NOW;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_inbound::AcceptedRecipient;

const DAY: u64 = 86_400;
const JO: &str = "jo@a.example";

#[test]
fn malformed_requests_write_nothing() {
    let (_d, s, jo) = one();
    let good = to(&s, &jo, &[JO]);
    let app = AcceptedRecipient {
        mailbox: None,
        ..good[0].clone()
    };
    let mut strange = good[0].clone();
    strange.mailbox.as_mut().unwrap().mailbox_id = "mb-1|w".into();
    let before = rows(&s);
    let many = vec![good[0].clone(); MAX_INBOUND_RECIPIENTS + 1];
    let mixed = [good[0].clone(), app];
    for (id, to, size) in [
        ("in_01", &good[..], None),
        ("in_01", &good, Some(0)),
        (
            "in_01",
            &good,
            Some(jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES + 1),
        ),
        ("in_zz", &good, Some(1)),
        ("in_01", &[], Some(1)),
        ("in_01", &many, Some(1)),
        ("in_01", &mixed, Some(1)),
        ("in_01", std::slice::from_ref(&strange), Some(1)),
    ] {
        assert_eq!(s.reserve_mailbox_inbound(id, to, size, NOW).unwrap(), None);
        if size == Some(1) {
            assert!(
                !s.record_mailbox_inbound_accepted(&reported(id, to), NOW)
                    .unwrap()
            );
        }
    }
    // Nor does the app's side take a mailbox's.
    assert!(
        s.reserve_mail_inbound("in_01", &good, NOW, &all)
            .unwrap()
            .is_none()
    );
    assert!(
        !s.record_mail_inbound_accepted(&reported("in_01", &good), NOW, &all)
            .unwrap()
    );
    assert_eq!(rows(&s), before);
}

/// App mail's rows are what they were, byte for byte, and are cleaned up as before, with a mailbox's
/// beside them; which the app's log, cleanup and teardown don't touch.
#[test]
fn app_mail_is_as_it_was() {
    let (_d, s, jo) = one();
    receiver(&s, "p1", "t1", "acme.test");
    let to_app = report("in_0a", "p1", &["Info@acme.test"]);
    s.reserve_mail_inbound("in_0a", &to_app.recipients, NOW, &all)
        .unwrap()
        .unwrap();
    let is = |k: &str, v: &str| (k.to_string(), v.to_string());
    let day = day_of(NOW);
    assert_eq!(
        rows(&s),
        [
            is(&format!("p1:{day:010}"), "1"),
            is(
                "in_0a|p1|info@acme.test",
                r#"{"day":11,"created_unix":1000000}"#
            ),
        ]
    );
    s.record_mail_inbound_accepted(&to_app, NOW, &all).unwrap();
    let app = [
        is(
            "in_0a|p1|info@acme.test",
            r#"{"in_id":"in_0a","project_id":"p1","recipient":"Info@acme.test","envelope_from":"a@sender.test","remote_ip":"192.0.2.1","size":1000,"created_unix":1000000,"state":"queued"}"#,
        ),
        is(
            "p1:00000000000001000000:in_0a|p1|info@acme.test",
            "in_0a|p1|info@acme.test",
        ),
        is(&format!("p1:{day:010}"), "1"),
    ];
    assert_eq!(rows(&s), app);

    let t = target(&s, &jo);
    accept(&s, "in_0b", &to(&s, &jo, &[JO]));
    let apps = |s: &Store| {
        let mut r = rows(s);
        r.retain(|(k, _)| !k.starts_with("mbx-"));
        r
    };
    assert_eq!(apps(&s), app);
    assert_eq!(s.list_mail_inbound("p1", 9).unwrap().len(), 1);
    assert!(s.list_mail_inbound("a", 9).unwrap().is_empty());
    // Unsettled, and gone after 30 days all the same.
    assert_eq!(
        s.gc_mail_inbound(NOW + 30 * DAY).unwrap(),
        2,
        "the day counters"
    );
    assert_eq!(apps(&s), app[..2]);
    assert_eq!(s.gc_mail_inbound(NOW + 30 * DAY + 1).unwrap(), 1);
    assert_eq!(apps(&s), []);
    s.delete_mail_inbound("a").unwrap();
    ready(&s, &t, "in_0b");
    // The store can still be copied, by this build or one before it: no table is new.
    let dir = tempfile::tempdir().unwrap();
    s.snapshot_to(&dir.path().join("copy")).unwrap();
}
