//! The gate for letters: which VM is let in, as whom. What a mailbox may write is
//! `mail_personal.rs`'s; here the sender is a VM's address, attested as somebody's.

use super::mail_gateway::alloc;
use super::mail_personal::{JO, X, ready};
use super::mail_send::{NOW, SUFFIX, WEB_HOST, authorize, code, ok, req, sender};
use super::*;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, RefusalCode, Stream};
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
