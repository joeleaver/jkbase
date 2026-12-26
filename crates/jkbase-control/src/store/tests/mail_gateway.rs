//! M3 gateway submission (D5): a tenant VM is identified by its source address, among this host's
//! VM allocations; only a project's app VM sends, and a key given with `AUTH` must be its own.
//! The address reaches the gate only as an attested [`GatewayPeer`] (`mail::attest`, which has its
//! own tests); here it is handed in directly, with the project the attestation named.

use super::mail_send::{NOW, SUFFIX, WEB_HOST, ok, req, sender};
use super::*;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, CheckResponse, RefusalCode};

pub(super) fn alloc(store: &Store, vm_id: &str, ip: &str, host_id: &str) {
    store
        .save_vm_allocation(&VmAllocation {
            project_id: vm_id.into(),
            ip: ip.into(),
            tap_device: "tap0".into(),
            mac: "AA:FC:00:00:00:02".into(),
            host_id: host_id.into(),
            placement_epoch: 0,
            held_since: None,
        })
        .unwrap();
}

/// A gateway send and the peer its ticket attested.
struct Gw {
    req: AuthorizeRequest,
    peer: Option<GatewayPeer>,
}

/// From `ip`, attested as project `a` of `t1`.
fn gw(ip: &str, key: Option<&str>) -> Gw {
    gw_as(ip, key, "t1", "a")
}

fn gw_as(ip: &str, key: Option<&str>, tenant: &str, project: &str) -> Gw {
    let mut r = req("unused", "hi@a.example.com", &["x@d.example"]);
    r.key_secret = key.map(str::to_owned);
    Gw {
        req: r,
        peer: Some(GatewayPeer {
            ip: ip.parse().unwrap(),
            owner: GatewayOwner {
                tenant_id: tenant.into(),
                project_id: project.into(),
                role: jkbase_common::vm_role::VmRole::App,
                held_since: None,
            },
        }),
    }
}

fn authorize_on(store: &Store, r: &Gw, host_id: &str) -> AuthorizeResponse {
    store
        .authorize_mail_send(
            &r.req,
            AuthorizeCtx {
                now: NOW,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
                mailto: true,
                host_id,
                gateway: r.peer.clone(),
                burst: &mut |_| true,
            },
        )
        .unwrap()
}

fn refused(r: AuthorizeResponse) -> RefusalCode {
    match r {
        AuthorizeResponse::Refused(r) => r.code,
        AuthorizeResponse::Authorized(a) => panic!("authorized {a:?}"),
    }
}

fn who(store: &Store, ip: &str, host_id: &str) -> Option<(String, String)> {
    store
        .mail_gateway_sender(ip.parse().unwrap(), host_id)
        .unwrap()
        .map(|k| (k.tenant_id, k.project_id))
}

#[test]
fn an_app_vm_submits_as_its_project_and_nothing_else_does() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    alloc(&store, "a", "172.16.0.2", "");
    // A dedicated DB VM of the same project: on the bridge, source-guarded, but never a sender.
    alloc(&store, "a.db", "172.16.0.3", "");
    let known = Some(("t1".to_string(), "a".to_string()));
    assert_eq!(who(&store, "172.16.0.2", "h"), known);
    assert_eq!(who(&store, "172.16.0.3", "h"), None, "the .db VM");
    assert_eq!(who(&store, "172.16.0.9", "h"), None, "no allocation");

    let auth = ok(authorize_on(&store, &gw("172.16.0.2", None), "h"));
    assert_eq!(auth.project_id, "a");
    let rec = store.get_mail_send(&auth.send_id).unwrap().unwrap();
    assert_eq!(
        (rec.tenant_id.as_str(), rec.key_id.as_str()),
        ("t1", GATEWAY_KEY_ID)
    );

    assert_eq!(
        refused(authorize_on(&store, &gw("172.16.0.3", None), "h")),
        RefusalCode::Unauthorized,
        "the .db VM is refused at the gate too"
    );
    assert_eq!(
        refused(authorize_on(&store, &gw("172.16.0.9", None), "h")),
        RefusalCode::Unauthorized
    );
    // With its own key (AUTH PLAIN): fine, and the ledger names the key.
    let auth = ok(authorize_on(&store, &gw("172.16.0.2", Some(&a)), "h"));
    let rec = store.get_mail_send(&auth.send_id).unwrap().unwrap();
    assert_ne!(rec.key_id, GATEWAY_KEY_ID);
    // A made-up key is refused even from the right VM.
    assert_eq!(
        refused(authorize_on(&store, &gw("172.16.0.2", Some("jkmk_x")), "h")),
        RefusalCode::Unauthorized
    );
    // Neither a key nor an address: nothing to send as.
    let mut none = gw("172.16.0.2", None);
    none.peer = None;
    assert_eq!(
        refused(authorize_on(&store, &none, "h")),
        RefusalCode::Unauthorized
    );
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// D5: a key from project A can't send as B inside B's VM, and B's VM can't use A's key to send as
/// A, even when both belong to one tenant.
#[test]
fn a_key_must_be_the_vms_own_project() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t1", "b.example.com");
    alloc(&store, "b", "172.16.0.4", "");
    let mut r = gw_as("172.16.0.4", Some(&a), "t1", "b");
    assert_eq!(
        refused(authorize_on(&store, &r, "h")),
        RefusalCode::Unauthorized
    );
    // Without the key, B's VM sends as B, and B may not use A's domain.
    r.req.key_secret = None;
    assert_eq!(
        refused(authorize_on(&store, &r, "h")),
        RefusalCode::FromNotAllowed
    );
    r.req.from = "hi@b.example.com".into();
    assert_eq!(ok(authorize_on(&store, &r, "h")).project_id, "b");
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// [R3]: under HA two hosts can hold the same address on their own islands; each resolves it to
/// its own VM only. A VM whose project can't send now isn't admitted.
#[test]
fn the_address_resolves_on_this_host_and_only_while_sendable() {
    let (store, path) = tmp_db();
    let _a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t2", "b.example.com");
    alloc(&store, "a", "172.16.0.5", "hostX");
    alloc(&store, "b", "172.16.0.6", "hostY");
    assert_eq!(who(&store, "172.16.0.5", "hostX").unwrap().1, "a");
    assert_eq!(who(&store, "172.16.0.5", "hostY"), None);
    assert_eq!(
        refused(authorize_on(&store, &gw("172.16.0.5", None), "hostY")),
        RefusalCode::Unauthorized
    );
    store.pause_mail_outbound("a", None, "abuse", NOW).unwrap();
    assert_eq!(who(&store, "172.16.0.5", "hostX"), None, "paused");
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// The worker's pre-submit check: a keyless gateway send has no key to revoke and proceeds; one
/// sent with `AUTH` stops when that key is revoked, as an API send does.
#[test]
fn a_spooled_gateway_send_proceeds_unless_its_auth_key_goes() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    alloc(&store, "a", "172.16.0.2", "");
    let keyless = ok(authorize_on(&store, &gw("172.16.0.2", None), "h")).send_id;
    let keyed = ok(authorize_on(&store, &gw("172.16.0.2", Some(&a)), "h")).send_id;
    for id in [&keyless, &keyed] {
        assert!(matches!(
            store.check_mail_send(id, SUFFIX, NOW).unwrap(),
            CheckResponse::Proceed { .. }
        ));
    }
    let key_id = store.list_mail_keys("a").unwrap()[0].key_id.clone();
    assert!(store.delete_mail_key("a", &key_id).unwrap());
    assert!(matches!(
        store.check_mail_send(&keyless, SUFFIX, NOW).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    assert!(matches!(
        store.check_mail_send(&keyed, SUFFIX, NOW).unwrap(),
        CheckResponse::Drop { .. }
    ));
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// An address two allocations on this host claim (a stale row beside the live one) names
/// nobody, whichever row would sort first; another host's row for it doesn't count.
#[test]
fn an_address_two_rows_claim_names_nobody() {
    let (store, path) = tmp_db();
    let _a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t2", "b.example.com");
    alloc(&store, "a", "172.16.0.7", "h");
    alloc(&store, "b", "172.16.0.7", "other");
    assert_eq!(who(&store, "172.16.0.7", "h").unwrap().1, "a");
    alloc(&store, "b", "172.16.0.7", "");
    assert_eq!(who(&store, "172.16.0.7", "h"), None);
    assert_eq!(
        refused(authorize_on(&store, &gw("172.16.0.7", None), "h")),
        RefusalCode::Unauthorized
    );
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// The attestation named `a`; by the time the send is authorized the address is `b`'s (a VM
/// replaced, its address reused). `b` didn't connect, so nobody sends.
#[test]
fn a_peer_attested_for_another_project_sends_as_nobody() {
    let (store, path) = tmp_db();
    let _a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t2", "b.example.com");
    alloc(&store, "b", "172.16.0.8", "");
    let mut r = gw("172.16.0.8", None);
    r.req.from = "hi@b.example.com".into();
    assert_eq!(
        refused(authorize_on(&store, &r, "h")),
        RefusalCode::Unauthorized
    );
    let mut r = gw_as("172.16.0.8", None, "t2", "b");
    r.req.from = "hi@b.example.com".into();
    assert_eq!(ok(authorize_on(&store, &r, "h")).project_id, "b");
    drop(store);
    let _ = std::fs::remove_file(path);
}

/// A ticket names one holding of the address, not just a project: once the project's allocation
/// is made anew (deleted and recreated, or moved), the VM that connected is gone, and a ticket from
/// its socket sends as nobody, even though the same project holds the address again.
#[test]
fn a_peer_attested_for_an_earlier_allocation_sends_as_nobody() {
    let (store, path) = tmp_db();
    let _a = sender(&store, "a", "t1", "a.example.com");
    let held = |ms| VmAllocation {
        project_id: "a".into(),
        ip: "172.16.0.8".into(),
        tap_device: "tap0".into(),
        mac: "AA:FC:00:00:00:02".into(),
        host_id: String::new(),
        placement_epoch: 1,
        held_since: Some(crate::host_clock::HeldSince {
            host_id: "h".into(),
            boot_id: "b".into(),
            mono_ms: ms,
        }),
    };
    store.save_vm_allocation(&held(1_000)).unwrap();
    let mut r = gw("172.16.0.8", None);
    r.peer.as_mut().unwrap().owner.held_since = held(1_000).held_since;
    assert_eq!(ok(authorize_on(&store, &r, "h")).project_id, "a");
    store.remove_vm_allocation("a").unwrap();
    store.save_vm_allocation(&held(2_000)).unwrap();
    assert_eq!(
        refused(authorize_on(&store, &r, "h")),
        RefusalCode::Unauthorized
    );
    drop(store);
    let _ = std::fs::remove_file(path);
}
