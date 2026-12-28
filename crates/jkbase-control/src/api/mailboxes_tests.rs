//! Mailbox API: owner-scoped, admin routes invisible without the token, nothing new while the
//! switch is off, and answers that say nothing of another customer.

use super::mail_outbound_tests::{admin, json, state, tenant};
use super::mailboxes::*;
use super::*;
use crate::store::PlaneStep;
use crate::store::test_support::{by, mail_sender};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::storage::StorageInUse;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const FREE: StorageInUse = StorageInUse {
    mail_disk: 0,
    elsewhere: 0,
};
const ROOM: u64 = 2 * MAIL_VM_SHARE_MIB as u64;

/// `state`, with a verified mail domain each and mailboxes on or off.
pub(super) fn ready(tag: &str, on: bool) -> Arc<AppState> {
    let mut st = Arc::into_inner(state(tag)).unwrap();
    st.mailboxes = on;
    st.mail_vm_budget_mib = ROOM;
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        mail_sender(&st.store, p, t, &format!("{p}.example"), false, 1);
    }
    Arc::new(st)
}

/// A tenant's request, by the routes as they are served.
pub(super) async fn call(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let backup = axum::routing::get(backup::get_project_backup);
    let app = routes().route("/projects/{id}/backup", backup);
    let app = app.layer(tenant(who)).with_state(st.clone());
    let req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    json(app.oneshot(req).await.unwrap()).await
}

const PLANE: &str = "/projects/a/mail/plane";
const ALL: &str = "/projects/a/mail/mailboxes";
const JO: &str = "/projects/a/mail/mailboxes/jo@a.example";

/// Switching them on wakes the provisioner, once: letters wait for their stream at the provider.
#[tokio::test]
async fn switching_mailboxes_on_wakes_the_provisioner() {
    let st = ready("mbx-kick", true);
    let woken = async || {
        tokio::select! {
            biased;
            _ = st.mail.provision_kick.notified() => true,
            _ = std::future::ready(()) => false,
        }
    };
    for first in [true, false] {
        let (s, _) = call(&st, "t1", "POST", PLANE, j!({})).await;
        assert_eq!((s, woken().await), (StatusCode::OK, first));
    }
}

#[tokio::test]
async fn a_mailbox_from_first_to_last() {
    let st = ready("mbx-flow", true);
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    assert_eq!(t1("GET", PLANE, j!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t1("GET", ALL, j!({})).await.0, StatusCode::NOT_FOUND);
    let (s, v) = t1("POST", PLANE, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("starting")));
    assert!(v.get("mbx_id").is_none(), "the VM's name is the operator's");
    let (s, v) = t1("POST", ALL, j!({"address": "jo@a.example"})).await;
    assert_eq!((s, &v["pending"]), (StatusCode::OK, &j!(true)));
    let c = j!({"add_aliases": ["x@a.example"], "suspended": true});
    let (s, v) = t1("PATCH", JO, c).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("suspended")));
    // A misspelt field is not a change that went well.
    let (s, _) = t1("PATCH", JO, j!({"quota": 5})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let long = j!({"add_aliases": ["x".repeat(64 * 1024)]});
    let app = routes().layer(tenant("t1")).with_state(st.clone());
    let req = axum::http::Request::patch(JO)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(long.to_string()))
        .unwrap();
    let s = app.oneshot(req).await.unwrap().status();
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let (s, v) = t1("DELETE", JO, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("deleted")));
    assert!(v["purge_unix"].is_u64());
    let restore = format!("{JO}/restore");
    let (s, v) = t1("POST", &restore, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("suspended")));
    let (_, v) = t1("GET", ALL, j!({})).await;
    assert_eq!(v.as_array().unwrap().len(), 1);
    let (_, v) = t1("GET", "/projects/a/mail/changes?limit=2", j!({})).await;
    assert_eq!(
        (&v[0]["what"], &v[1]["what"]),
        (&j!("restore"), &j!("delete"))
    );
    assert_eq!(v.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn while_it_is_off_nothing_new_but_reading_and_deleting() {
    let st = ready("mbx-off", false);
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    let off = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(t1("POST", PLANE, j!({})).await.0, off);
    // Made while it was on, by a newer build.
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    let jo = st
        .store
        .add_mailbox("a", by("t1"), "jo@a.example", None, FREE, 1);
    jo.unwrap().unwrap();
    assert_eq!(
        t1("POST", ALL, j!({"address": "al@a.example"})).await.0,
        off
    );
    assert_eq!(t1("PATCH", JO, j!({})).await.0, off);
    let (s, plane) = t1("GET", PLANE, j!({})).await;
    assert_eq!((s, &plane["available"]), (StatusCode::OK, &j!(false)));
    assert_eq!(t1("GET", ALL, j!({})).await.1[0]["address"], "jo@a.example");
    assert_eq!(t1("DELETE", JO, j!({})).await.0, StatusCode::OK);
    assert_eq!(t1("POST", &format!("{JO}/restore"), j!({})).await.0, off);
    // Not to somebody else's question, which gets the usual answer.
    assert_eq!(
        call(&st, "t2", "POST", PLANE, j!({})).await.0,
        StatusCode::NOT_FOUND
    );
    // This build can't do it yet, and says so to the check before each start too.
    assert!(!jkbase_common::needs::SERVER_CAPABILITIES.contains(&jkbase_common::needs::MAILBOXES));
}

#[tokio::test]
async fn another_customer_gets_the_same_404_everywhere() {
    let st = ready("mbx-iso", true);
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    st.store.enable_mailboxes("b", "t2", ROOM, 1).unwrap();
    let add = |p, t, a| {
        st.store
            .add_mailbox(p, by(t), a, None, FREE, 1)
            .unwrap()
            .unwrap()
    };
    let before = add("a", "t1", "jo@a.example");
    add("b", "t2", "jo@b.example");
    let restore = format!("{JO}/restore");
    for (m, p, b) in [
        ("GET", PLANE, j!({})),
        ("POST", PLANE, j!({})),
        ("GET", ALL, j!({})),
        ("POST", ALL, j!({"address": "x@a.example"})),
        ("PATCH", JO, j!({"suspended": true})),
        ("DELETE", JO, j!({})),
        ("POST", restore.as_str(), j!({})),
        ("GET", "/projects/a/mail/changes", j!({})),
    ] {
        let (s, theirs) = call(&st, "t2", m, p, b.clone()).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{m} {p}");
        let nobodys = p.replace("/a/", "/nobody/");
        let (s, none) = call(&st, "t2", m, &nobodys, b).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let as_a = none["error"].to_string().replace("nobody", "a");
        assert_eq!(theirs["error"].to_string(), as_a, "{m} {p}");
    }
    assert_eq!(st.store.list_mailboxes("a").unwrap(), Some(vec![before]));
    // An address on another's domain, taken or free, and on nobody's: the same words.
    let mut said = std::collections::HashSet::new();
    for a in ["jo@b.example", "free@b.example", "jo@c.example"] {
        let (s, v) = call(&st, "t1", "POST", ALL, j!({"address": a})).await;
        assert_eq!(s, StatusCode::CONFLICT);
        let e = v["error"].as_str().unwrap();
        said.insert(e.replace("b.example", "_").replace("c.example", "_"));
    }
    assert_eq!(said.len(), 1, "{said:?}");
}

#[tokio::test]
async fn without_the_operators_approval() {
    let st = ready("mbx-appr", true);
    st.store.revoke_mail("a", "", 1).unwrap();
    let (s, _) = call(&st, "t1", "POST", PLANE, j!({})).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_operators_routes() {
    let st = ready("mbx-admin", true);
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    let limits = |h, id: &str, n| {
        let b = Json(MailboxLimitsBody { max_mailboxes: n });
        admin_set_mailbox_limits(State(st.clone()), h, Path(id.into()), b)
    };
    let none = axum::http::HeaderMap::new;
    let list = |h| admin_list_planes(State(st.clone()), h);
    assert_eq!(list(none()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(limits(none(), "a", 3).await.status(), StatusCode::NOT_FOUND);
    let (s, v) = json(limits(admin(), "a", 3).await).await;
    assert_eq!((s, &v["max_mailboxes"]), (StatusCode::OK, &j!(3)));
    for n in [0, Store::MAX_MAILBOXES_CEILING + 1] {
        assert_eq!(
            limits(admin(), "a", n).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        limits(admin(), "b", 3).await.status(),
        StatusCode::NOT_FOUND
    );
    let (_, v) = json(list(admin()).await).await;
    assert_eq!(
        (&v[0]["project_id"], &v[0]["mailboxes"]),
        (&j!("a"), &j!(0))
    );
    assert_eq!(v.as_array().unwrap().len(), 1);
    let budget = |h| admin_mail_budget(State(st.clone()), h);
    assert_eq!(budget(none()).await.status(), StatusCode::NOT_FOUND);
    let (_, v) = json(budget(admin()).await).await;
    let want = j!({"budget_mib": ROOM, "per_project_mib": ROOM / 2, "reserved_mib": ROOM / 2, "deleted_mib": 0});
    assert_eq!(v, want);
}

/// Over the budget the customer hears what it hears while mailboxes are off, and no number. Why a
/// plane failed is the operator's to know too, and its secret nobody's.
#[tokio::test]
async fn what_only_the_operator_sees() {
    let mut st = Arc::into_inner(ready("mbx-room", true)).unwrap();
    st.mail_vm_budget_mib = ROOM / 2;
    let mut st = Arc::new(st);
    let (s, _) = call(&st, "t2", "POST", "/projects/b/mail/plane", j!({})).await;
    assert_eq!(s, StatusCode::OK);
    let full = call(&st, "t1", "POST", PLANE, j!({})).await;
    Arc::get_mut(&mut st).unwrap().mailboxes = false;
    assert_eq!(full, call(&st, "t1", "POST", PLANE, j!({})).await);
    assert_eq!(full.0, StatusCode::SERVICE_UNAVAILABLE);

    let seen = st.store.mailbox_plane("b").unwrap().unwrap();
    let failed = PlaneStep::Failed("no slot left");
    st.store.step_mailbox_plane(&seen, failed).unwrap().unwrap();
    let secret = st.store.mail_management_secret("b", &seen.mbx_id).unwrap();
    let (_, all) = json(admin_list_planes(State(st.clone()), admin()).await).await;
    assert_eq!(all[0]["failure"], "no slot left");
    assert_eq!(all[0]["disk_mib"], 512);
    let mut said = all.to_string();
    for p in ["/projects/b/mail/plane", "/projects/b/mail/changes"] {
        let (s, v) = call(&st, "t2", "GET", p, j!({})).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!v.to_string().contains("no slot left"), "{p}: {v}");
        said += &v.to_string();
    }
    assert!(!said.contains(secret.expose()));
}

/// The project's files are measured, its mail disk once.
#[tokio::test]
async fn the_storage_quota_counts_the_disk_beside_the_files() {
    let st = ready("mbx-storage", true);
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    let max = 4u64 << 30;
    let limits = crate::store::QuotaLimits {
        storage_bytes_max: max,
        ..crate::store::DEFAULT_QUOTA
    };
    st.store.set_quota("a", &limits).unwrap();
    // The app's disk, sparse, at its full size: 4 GiB less a mail disk of 3 and a byte.
    let dir = super::git::data_dir(&st);
    let file = |role, len| {
        let path = jkbase_common::storage::data_disk_image(dir, "a", role);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(len).unwrap();
    };
    use jkbase_common::vm_role::VmRole;
    let ask = || call(&st, "t1", "POST", ALL, j!({"address": "jo@a.example"}));
    file(VmRole::App, (1 << 30) + 1);
    let (s, v) = ask().await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains("3072 MiB"), "{v}");
    file(VmRole::App, 1 << 30);
    file(VmRole::Mail, 512 << 20);
    let (s, v) = ask().await;
    assert_eq!(s, StatusCode::OK, "{v}");
    file(VmRole::Mail, 3 << 30);
    let (s, _) = call(&st, "t1", "PATCH", JO, j!({"quota_bytes": 2560u64 << 20})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(&st, "t1", "PATCH", JO, j!({"quota_bytes": 1u64 << 30})).await;
    assert_eq!(s, StatusCode::OK);
}

/// Deleting the project takes its mailboxes, says so by the plane's own id, and leaves the others'.
#[tokio::test]
async fn deleting_the_project_deletes_its_mailboxes() {
    let st = ready("mbx-del", true);
    st.store.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    st.store.enable_mailboxes("b", "t2", ROOM, 1).unwrap();
    let id = st.store.mailbox_plane("a").unwrap().unwrap().mbx_id;
    let app = Router::new()
        .route("/projects/{id}", delete(super::projects::delete_project))
        .layer(tenant("t1"))
        .with_state(st.clone());
    let req = axum::http::Request::delete("/projects/a")
        .body(axum::body::Body::empty())
        .unwrap();
    assert!(app.oneshot(req).await.unwrap().status().is_success());
    let left = st.store.list_mailbox_planes().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].project_id, "b");
    assert!(st.store.mailbox_purged(&id, "any").unwrap());
}

/// The API as it is served has these routes, and lets the console's PATCH through.
#[tokio::test]
async fn they_are_served_behind_the_sign_in() {
    let st = ready("mbx-served", true);
    let send = |method: &str, path: &str| {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("origin", "https://console.p.example")
            .header("access-control-request-method", "PATCH")
            .body(axum::body::Body::empty())
            .unwrap();
        router(st.clone(), "p.example".into()).oneshot(req)
    };
    for (m, p) in [("GET", PLANE), ("POST", ALL), ("PATCH", JO), ("DELETE", JO)] {
        let s = send(m, p).await.unwrap().status();
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {p}");
    }
    let r = send("OPTIONS", JO).await.unwrap();
    let allowed = r.headers()["access-control-allow-methods"]
        .to_str()
        .unwrap();
    assert!(allowed.contains("PATCH"), "{allowed}");
}

/// The owner and the operator read when the last copy was made and, apart from that, how far one was
/// checked: never more than the letters. Another customer reads nothing.
#[tokio::test]
async fn how_its_backups_stand() {
    use crate::store::{CopyFile, SentObject};
    let st = ready("mbx-backup", true);
    call(&st, "t1", "POST", PLANE, j!({})).await;
    let mail = async || {
        let (s, v) = call(&st, "t1", "GET", "/projects/a/backup", j!({})).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["disk"], Value::Null, "no app disk's backup is on");
        let items = v["items"].as_array().unwrap().clone();
        items.into_iter().find(|i| i["kind"] == "mail")
    };
    let planes = async || {
        json(admin_list_planes(State(st.clone()), admin()).await)
            .await
            .1
    };
    assert_eq!(mail().await, None, "no disk yet");
    assert_eq!(planes().await[0]["backup"], Value::Null);

    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    let seen = st.store.record_mail_vm(&seen).unwrap().plane;
    (st.store.step_mailbox_plane(&seen, PlaneStep::On).unwrap()).unwrap();
    let none = &planes().await[0]["backup"];
    assert_eq!(
        (&none["kind"], &none["nightly"]),
        (&j!("mail"), &Value::Null)
    );

    let unseen = mail().await.unwrap();
    assert_eq!(unseen["nightly"], Value::Null, "before the job ever looked");
    let item = st.store.mail_disk_item("a", &seen.mbx_id).unwrap().unwrap();
    assert_eq!(mail().await.unwrap()["nightly"], Value::Null, "none yet");
    let copy = |name: &str, taken| {
        let sent = SentObject {
            name: name.into(),
            version_id: "v".into(),
        };
        let main = CopyFile {
            file_id: name.into(),
            version_id: "v".into(),
            sealed_size: 1,
            sealed_sha256: String::new(),
            inner_size: 1,
            encoding: "zstd".into(),
            data_size: 1,
            data_sha256: String::new(),
        };
        (st.store.record_mail_disk_copy(&item, sent, taken, main)).unwrap();
    };
    let now = auth::timestamp();
    copy("r/1", now - 20);
    let one = mail().await.unwrap();
    assert_eq!(one["nightly"]["data_unix"], now - 20);
    assert_eq!(one["nightly"]["checked_unix"], Value::Null);
    assert!(one.get("last_checked").is_none(), "copied is not checked");

    st.store.record_copy_verdict("r/1", "v", true, now).unwrap();
    copy("r/2", now - 10);
    let two = mail().await.unwrap();
    assert_eq!(two["nightly"]["data_unix"], now - 10);
    assert_eq!(two["nightly"]["checked_unix"], Value::Null);
    let checked = &two["last_checked"];
    assert_eq!(checked["copy"]["data_unix"], now - 20);
    assert_eq!(checked["copy"]["checked_unix"], now);
    assert_eq!(checked["read"], j!(["mail"]));
    assert!(checked.get("newest_may_be_missing").is_none(), "not told");
    assert_eq!(planes().await[0]["backup"], two);

    let (s, _) = call(&st, "t2", "GET", "/projects/a/backup", j!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}
