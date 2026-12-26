//! The gate for letters: which VM is let in, as whom. What a mailbox may write is
//! `mail_personal.rs`'s; here the sender is a VM's address, attested as somebody's.

use super::mail_gateway::alloc;
use super::mail_personal::{JO, X, Y, mail_id, ready};
use super::mail_send::{NOW, SUFFIX, WEB_HOST, authorize, code, ok, provision, req, sender};
use super::mailboxes::{FREE, mbx};
use super::*;
use crate::store::test_support::{by, mail_sender};
use jkbase_common::mail_edge::{
    AuthorizeRequest, AuthorizeResponse, CheckResponse, RefusalCode, Stream,
};
use jkbase_common::vm_role::VmRole;

const APP: &str = "172.16.0.2";
const MAIL: &str = "172.16.0.3";
const DB: &str = "172.16.0.4";
const DENIED: RefusalCode = RefusalCode::Unauthorized;

fn vms() -> (tempfile::TempDir, Store) {
    let (d, s, _) = ready();
    alloc(&s, "a", APP, "");
    alloc(&s, "a.mail", MAIL, "");
    alloc(&s, "a.db", DB, "");
    (d, s)
}

fn letter() -> AuthorizeRequest {
    AuthorizeRequest {
        key_secret: None,
        stream: Stream::Personal,
        mail_from: Some(JO.into()),
        body_hash: None,
        ..req("unused", JO, &[X])
    }
}

/// `project`'s VM of `role`, as attested at `ip`.
fn peer(ip: &str, project: &str, role: VmRole) -> GatewayPeer {
    GatewayPeer {
        ip: ip.parse().unwrap(),
        owner: GatewayOwner {
            tenant_id: "t1".into(),
            project_id: project.into(),
            role,
            held_since: None,
        },
    }
}

fn ctx<'a>(
    gateway: Option<GatewayPeer>,
    burst: &'a mut dyn FnMut(&str) -> bool,
) -> AuthorizeCtx<'a> {
    AuthorizeCtx {
        now: NOW,
        mail_suffix: SUFFIX,
        web_host: WEB_HOST,
        mailto: true,
        host_id: "h",
        gateway,
        burst,
    }
}

fn write(s: &Store, r: &AuthorizeRequest, p: Option<GatewayPeer>) -> AuthorizeResponse {
    s.authorize_letter(r, ctx(p, &mut |_| true)).unwrap()
}

#[test]
fn only_the_projects_mail_vm_writes_letters() {
    let (_d, s) = vms();
    let a = ok(write(&s, &letter(), Some(peer(MAIL, "a", VmRole::Mail))));
    let rec = s.get_mail_send(&a.send_id).unwrap().unwrap();
    assert_eq!(
        (rec.project_id.as_str(), rec.stream),
        ("a", Stream::Personal)
    );

    assert_eq!(code(write(&s, &letter(), None)), DENIED, "nobody attested");
    for (ip, role) in [
        (APP, VmRole::App),
        (DB, VmRole::Db),
        // Attested as one VM at an address another holds.
        (APP, VmRole::Mail),
        (DB, VmRole::Mail),
        (MAIL, VmRole::App),
        ("172.16.0.9", VmRole::Mail),
    ] {
        let r = write(&s, &letter(), Some(peer(ip, "a", role)));
        assert_eq!(code(r), DENIED, "{ip} {role:?}");
    }
}

#[test]
fn an_address_that_changed_hands_writes_nothing() {
    let (_d, s) = vms();
    sender(&s, "b", "t1", "b.example");
    alloc(&s, "b.mail", "172.16.0.5", "");
    let was_a = peer("172.16.0.5", "a", VmRole::Mail);
    assert_eq!(code(write(&s, &letter(), Some(was_a))), DENIED);
    // And b's own mail VM writes as b's mailboxes, not as a's.
    crate::store::test_support::mailbox(&s, "b", "t1", "mia@b.example", NOW);
    let b = || Some(peer("172.16.0.5", "b", VmRole::Mail));
    let as_jo = code(write(&s, &letter(), b()));
    assert_eq!(as_jo, RefusalCode::FromNotAllowed);
    let mia = AuthorizeRequest {
        from: "mia@b.example".into(),
        mail_from: Some("mia@b.example".into()),
        ..letter()
    };
    ok(write(&s, &mia, b()));
}

#[test]
fn what_a_mail_vm_asks_for_changes_nothing() {
    let (_d, s) = vms();
    let from_mail = || Some(peer(MAIL, "a", VmRole::Mail));
    for stream in [Stream::Transactional, Stream::Marketing] {
        let r = AuthorizeRequest { stream, ..letter() };
        let got = code(write(&s, &r, from_mail()));
        assert_eq!(got, RefusalCode::StreamUnavailable, "{stream:?}");
    }
    let r = AuthorizeRequest {
        key_secret: Some("k".into()),
        ..letter()
    };
    assert_eq!(code(write(&s, &r, from_mail())), DENIED);
    let r = AuthorizeRequest {
        list: Some("news".into()),
        ..letter()
    };
    assert_eq!(code(write(&s, &r, from_mail())), DENIED);
    for mail_from in [None, Some(""), Some("al@a.example")] {
        let r = AuthorizeRequest {
            mail_from: mail_from.map(Into::into),
            ..letter()
        };
        let got = code(write(&s, &r, from_mail()));
        assert_eq!(got, RefusalCode::FromNotAllowed, "{mail_from:?}");
    }
}

/// The apps' gate takes no mail VM and no letter, whoever asks.
#[test]
fn the_apps_gate_is_closed_to_letters() {
    let (_d, s, key) = ready();
    alloc(&s, "a", APP, "");
    alloc(&s, "a.mail", MAIL, "");
    let send = |r: &AuthorizeRequest, p| {
        s.authorize_mail_send(r, ctx(Some(p), &mut |_| true))
            .unwrap()
    };
    let app_mail = AuthorizeRequest {
        key_secret: None,
        ..req("unused", JO, &[X])
    };
    ok(send(&app_mail, peer(APP, "a", VmRole::App)));
    for key_secret in [None, Some(key.clone())] {
        let r = AuthorizeRequest {
            key_secret,
            ..app_mail.clone()
        };
        let got = code(send(&r, peer(MAIL, "a", VmRole::Mail)));
        assert_eq!(got, DENIED);
    }
    code(send(&letter(), peer(APP, "a", VmRole::App)));
    let mut keyed = letter();
    keyed.key_secret = Some(key);
    code(authorize(&s, &keyed));
}

/// The edge is told a mail VM's name even while it may not send (its letters wait); an app's only
/// while it may.
#[test]
fn a_paused_projects_mail_vm_is_still_named() {
    let (_d, s) = vms();
    let named = |ip: &str| {
        s.mail_gateway_sender(ip.parse().unwrap(), "h")
            .unwrap()
            .map(|o| (o.project_id, o.role))
    };
    let mail = Some(("a".to_string(), VmRole::Mail));
    assert_eq!(named(APP), Some(("a".to_string(), VmRole::App)));
    assert_eq!(named(MAIL), mail);
    s.pause_mail_outbound("a", None, "", NOW).unwrap();
    assert_eq!((named(APP), named(MAIL), named(DB)), (None, mail, None));
    let r = write(&s, &letter(), Some(peer(MAIL, "a", VmRole::Mail)));
    assert_eq!(code(r), RefusalCode::Paused);
}

/// A mailbox on a domain the provider doesn't have yet: its letters wait.
#[test]
fn a_new_domain_keeps_letters_waiting() {
    let (_d, s) = vms();
    let id = s.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let mut p = s.get_mail_provisioned(&id).unwrap().unwrap();
    p.identities.clear();
    s.put_mail_provisioned(&p).unwrap();
    let from = |from: &str| {
        let r = AuthorizeRequest {
            from: from.into(),
            mail_from: Some(from.into()),
            ..letter()
        };
        code(write(&s, &r, Some(peer(MAIL, "a", VmRole::Mail))))
    };
    assert_eq!(from(JO), RefusalCode::StreamUnavailable);
    assert_eq!(from("no@a.example"), RefusalCode::FromNotAllowed);
}

/// jo's second address. The domain above its own is verified and at the provider all along, and
/// must never answer for it.
const SUB: &str = "jo@sub.a.example";

fn with_subdomain() -> (tempfile::TempDir, Store) {
    let (d, s) = vms();
    mail_sender(&s, "a", "t1", "sub.a.example", false, NOW);
    let md = s.get_mail_domain("sub.a.example").unwrap().unwrap();
    provision(&s, "a", "sub.a.example", &md.dom_id);
    provisioned(&s, |p| p.streams = Stream::ALL.to_vec());
    let c = MailboxChange {
        add_aliases: vec![SUB.into()],
        ..Default::default()
    };
    jo(&s, c);
    (d, s)
}

fn jo(s: &Store, c: MailboxChange) {
    let r = s.change_mailbox("a", by("t1"), JO, &c, FREE, NOW);
    r.unwrap().unwrap();
}

fn provisioned(s: &Store, f: impl FnOnce(&mut MailProvisioned)) {
    let mut p = s.get_mail_provisioned(&mail_id(s)).unwrap().unwrap();
    f(&mut p);
    s.put_mail_provisioned(&p).unwrap();
}

/// `field` of a row as a newer build may write it.
pub(super) fn newer(
    s: &Store,
    table: redb::TableDefinition<&'static str, &'static [u8]>,
    key: &str,
    field: &str,
) {
    let txn = s.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(table).unwrap();
        let mut row: serde_json::Value =
            serde_json::from_slice(t.get(key).unwrap().unwrap().value()).unwrap();
        assert!(row[field].is_string(), "{row}");
        row[field] = "from_a_newer_build".into();
        let row = serde_json::to_vec(&row).unwrap();
        t.insert(key, row.as_slice()).unwrap();
    }
    txn.commit().unwrap();
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Says {
    Go,
    Wait,
    Never,
}
use Says::*;

fn from_sub() -> AuthorizeRequest {
    AuthorizeRequest {
        from: SUB.into(),
        mail_from: Some(SUB.into()),
        ..letter()
    }
}

/// What the mail server is told: `250`, `451` or `550` (the edge's `transient_refusals_are_4xx`).
fn gate_says(s: &Store) -> Says {
    match write(s, &from_sub(), Some(peer(MAIL, "a", VmRole::Mail))) {
        AuthorizeResponse::Authorized(_) => Go,
        AuthorizeResponse::Refused(r) => match r.code {
            RefusalCode::Paused | RefusalCode::StreamUnavailable | RefusalCode::RateLimited => Wait,
            _ => Never,
        },
    }
}

fn worker_says(s: &Store, id: &str) -> Says {
    match s.check_mail_send(id, SUFFIX, NOW).unwrap() {
        CheckResponse::Proceed { .. } => Go,
        CheckResponse::Hold { .. } => Wait,
        CheckResponse::Drop { reason } => {
            assert!(!reason.is_empty() && !reason.contains('@'), "{reason}");
            Never
        }
    }
}

/// Whatever changes, a new letter and one accepted before get the same answer: what the gate would
/// take goes, what it would have the mail server keep is kept, and only what it would return to its
/// writer for good fails.
#[test]
fn the_gate_and_the_worker_judge_a_letter_alike() {
    type Change = fn(&Store);
    let suspend = |s: &Store| {
        let suspended = Some(true);
        jo(
            s,
            MailboxChange {
                suspended,
                ..Default::default()
            },
        )
    };
    let changes: &[(&str, Says, Change)] = &[
        ("nothing", Go, |_| {}),
        ("the project is paused", Wait, |s| {
            s.pause_mail_outbound("a", None, "", NOW).unwrap();
        }),
        ("the stream is paused", Wait, |s| {
            let personal = Some(Stream::Personal);
            s.pause_mail_outbound("a", personal, "", NOW).unwrap();
        }),
        ("everything is paused", Wait, |s| {
            s.set_global_mail_pause(true, "", NOW).unwrap();
        }),
        ("the provider lost the tenant", Wait, |s| {
            provisioned(s, |p| p.streams.retain(|s| *s != Stream::Personal));
        }),
        ("the provider lost the identity", Wait, |s| {
            provisioned(s, |p| {
                p.identities.remove("sub.a.example").unwrap();
                assert!(p.identities.contains_key("a.example"));
            });
        }),
        ("the identity is of an earlier domain row", Wait, |s| {
            provisioned(s, |p| {
                p.identities.get_mut("sub.a.example").unwrap().dom_id = "old".into();
            });
        }),
        ("a newer build's outbound state", Wait, |s| {
            newer(s, MAIL_OUTBOUND, "a", "state");
        }),
        ("a newer build's mail approval", Wait, |s| {
            newer(s, MAIL_APPROVALS, "a", "state");
        }),
        ("a newer build's mail domain", Wait, |s| {
            newer(s, MAIL_DOMAINS, "sub.a.example", "status");
        }),
        ("a newer build's domain", Wait, |s| {
            newer(s, DOMAINS, "sub.a.example", "status");
        }),
        ("a newer build's mailbox", Wait, |s| {
            newer(s, MAILBOXES, &format!("{}|{JO}", mbx(s, "a")), "state");
        }),
        ("the mailbox is suspended", Never, suspend),
        ("the mailbox is deleted", Never, |s| {
            s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
        }),
        ("the alias is gone", Never, |s| {
            let c = MailboxChange {
                remove_aliases: vec![SUB.into()],
                ..Default::default()
            };
            jo(s, c);
        }),
        ("the mail domain is gone", Never, |s| {
            s.remove_mail_domain("a", "sub.a.example").unwrap();
        }),
        ("the domain is gone", Never, |s| {
            s.remove_domain("sub.a.example").unwrap();
        }),
        ("mail is no longer approved", Never, |s| {
            s.revoke_mail("a", "", NOW).unwrap();
        }),
        (
            "mail is no longer approved, outbound is a newer build's",
            Never,
            |s| {
                s.revoke_mail("a", "", NOW).unwrap();
                newer(s, MAIL_OUTBOUND, "a", "state");
            },
        ),
        (
            "outbound is only requested, the approval is a newer build's",
            Never,
            |s| {
                let mut o = s.get_mail_outbound("a").unwrap().unwrap();
                o.state = OutboundState::Requested;
                let row = serde_json::to_vec(&o).unwrap();
                let txn = s.db.begin_write().unwrap();
                let mut t = txn.open_table(MAIL_OUTBOUND).unwrap();
                t.insert("a", row.as_slice()).unwrap();
                drop(t);
                txn.commit().unwrap();
                newer(s, MAIL_APPROVALS, "a", "state");
            },
        ),
        ("outbound mail is gone", Never, |s| {
            s.delete_mail_outbound("a").unwrap();
        }),
    ];
    for (what, says, change) in changes {
        let (_d, s) = with_subdomain();
        let mail_vm = Some(peer(MAIL, "a", VmRole::Mail));
        let accepted = ok(write(&s, &from_sub(), mail_vm)).send_id;
        change(&s);
        assert_eq!(gate_says(&s), *says, "{what}: at the gate");
        assert_eq!(worker_says(&s, &accepted), *says, "{what}: once accepted");
    }
}

/// A letter whose own record a newer build moved on is neither sent nor thrown away; a settled one
/// is not kept.
#[test]
fn a_letter_in_a_newer_builds_state_is_held() {
    let (_d, s) = with_subdomain();
    let mail_vm = || Some(peer(MAIL, "a", VmRole::Mail));
    let accepted = ok(write(&s, &from_sub(), mail_vm())).send_id;
    newer(&s, MAIL_SENDS, &accepted, "state");
    assert_eq!(worker_says(&s, &accepted), Wait);

    let settled = ok(write(&s, &from_sub(), mail_vm())).send_id;
    s.fail_mail_send(&settled, None, "refused", NOW).unwrap();
    assert_eq!(worker_says(&s, &settled), Never);
}

/// An app's send keeps its own answer: a state this build doesn't know drops it.
#[test]
fn an_apps_send_in_a_newer_builds_state_is_dropped() {
    let newer_row: [(redb::TableDefinition<_, _>, Option<&str>); 3] = [
        (MAIL_OUTBOUND, Some("a")),
        (MAIL_APPROVALS, Some("a")),
        (MAIL_SENDS, None),
    ];
    for (table, key) in newer_row {
        let (_d, s, secret) = ready();
        let id = ok(authorize(&s, &req(&secret, JO, &[X]))).send_id;
        assert_eq!(worker_says(&s, &id), Go);
        newer(&s, table, key.unwrap_or(&id), "state");
        assert_eq!(worker_says(&s, &id), Never, "{table}");
    }
}

/// The caps are the gate's alone: an accepted letter was counted, and goes.
#[test]
fn an_accepted_letter_goes_whatever_room_is_left() {
    let (_d, s) = with_subdomain();
    let mail_vm = Some(peer(MAIL, "a", VmRole::Mail));
    let accepted = ok(write(&s, &from_sub(), mail_vm)).send_id;
    let mut q = s.get_quota("a").unwrap();
    q.mail_sent_per_day = 1;
    s.set_quota("a", &q).unwrap();
    assert_eq!((gate_says(&s), worker_says(&s, &accepted)), (Wait, Go));
}

/// Until writers get failure notices, the log is where a letter that didn't reach somebody shows.
#[test]
fn a_recipient_taken_off_a_letter_shows_as_a_failure() {
    let (_d, s) = vms();
    let to = [X, Y].map(String::from).to_vec();
    let r = AuthorizeRequest {
        recipients: to,
        ..letter()
    };
    let id = ok(write(&s, &r, Some(peer(MAIL, "a", VmRole::Mail)))).send_id;
    let mail_id = mail_id(&s);
    let txn = s.db.begin_write().unwrap();
    for _ in 0..PERSONAL_BOUNCES_REFUSED {
        Store::add_personal_bounce_in(&txn, &mail_id, X, NOW).unwrap();
    }
    txn.commit().unwrap();
    assert_eq!(
        s.check_mail_send(&id, SUFFIX, NOW).unwrap(),
        CheckResponse::Proceed {
            recipients: vec![Y.into()]
        }
    );
    s.submitted_personal_send(&id, &[Y], "ses-1", NOW).unwrap();
    let failed = s.list_mail_sends("a", 9, true).unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].suppressed, [X]);
}
