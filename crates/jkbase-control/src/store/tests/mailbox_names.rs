//! From a mail program's TLS name to the project, and to no other.

use super::mailboxes::{NOW, mbx, two};
use super::*;

fn found(s: &Store, id: &str) -> Option<String> {
    s.mailbox_plane_named(id).unwrap().map(|p| p.project_id)
}

#[test]
fn a_name_leads_to_its_own_project_alone() {
    let (_d, s) = two();
    let (a, b) = (mbx(&s, "a"), mbx(&s, "b"));
    assert_eq!(found(&s, &a).as_deref(), Some("a"));
    assert_eq!(found(&s, &b).as_deref(), Some("b"));
    let unused = auth::generate_mailbox_id("mbx");
    for other in [
        "",
        "a",
        "mbx-",
        &a[..35],
        &a.to_uppercase(),
        &format!("{a}0"),
        &unused,
    ] {
        assert_eq!(found(&s, other), None, "{other:?}");
    }
}

#[test]
fn a_name_stops_with_the_approval_and_with_the_project() {
    let (_d, s) = two();
    let (a, b) = (mbx(&s, "a"), mbx(&s, "b"));
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(found(&s, &a), None, "revoked");
    s.approve_mail("a", "", NOW).unwrap();
    assert_eq!(found(&s, &a).as_deref(), Some("a"));

    // The project's name taken again, its plane left behind.
    let p = s.get_project("b").unwrap().unwrap();
    s.delete_project("b").unwrap();
    assert_eq!(found(&s, &b), None, "deleted");
    let p = Project {
        generation: None,
        ..p
    };
    s.create_project(&p).unwrap();
    s.approve_mail("b", "", NOW).unwrap();
    assert_eq!(found(&s, &b), None, "somebody else's project now");
}
