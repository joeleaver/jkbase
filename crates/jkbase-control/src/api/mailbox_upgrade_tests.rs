//! The operator's upgrade of a mail server: who may ask, that asking twice begins one, and what a
//! refusal says.

use super::mail_outbound_tests::{json, tenant};
use super::mailboxes_tests::ready;
use super::*;
use crate::store::{MailboxPlane, PlaneState, PlaneStep, UpgradeMove, UpgradeStep};
use anyhow::Context;
use serde_json::{Value, json as j};
use std::sync::Mutex;
use tower::ServiceExt;

const A: &str = "/admin/mail/planes/a/upgrade";
const ROOM: u64 = 2 * jkbase_common::mailbox::MAIL_VM_SHARE_MIB as u64;

type During = Box<dyn FnMut(&Store) + Send>;

/// The server, as far as it is asked.
#[derive(Default)]
struct Versions {
    /// `None`: it can't tell.
    newest: Mutex<Option<bool>>,
    /// What happens while it looks.
    during: Mutex<Option<(Store, During)>>,
}

#[async_trait::async_trait]
impl MailVersions for Versions {
    async fn has_newest(&self, project_id: &str) -> anyhow::Result<bool> {
        assert_eq!(project_id, "a");
        if let Some((store, during)) = &mut *self.during.lock().unwrap() {
            during(store);
        }
        self.newest.lock().unwrap().context("no image")
    }
}

/// `a` and `b` serve, and there is a newer version.
fn serving(tag: &str) -> (Arc<AppState>, Arc<Versions>) {
    let st = ready(tag, true);
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        st.store.enable_mailboxes(p, t, ROOM, 1).unwrap();
        let seen = st.store.record_mail_vm(&plane(&st, p)).unwrap().plane;
        let on = st.store.step_mailbox_plane(&seen, PlaneStep::On).unwrap();
        on.unwrap();
    }
    let versions = Arc::new(Versions::default());
    *versions.newest.lock().unwrap() = Some(false);
    assert!(st.mail_versions.set(versions.clone()).is_ok());
    (st, versions)
}

fn plane(st: &AppState, project: &str) -> MailboxPlane {
    st.store.mailbox_plane(project).unwrap().unwrap()
}

fn go(store: &Store, to: UpgradeMove) {
    let seen = store.mailbox_plane("a").unwrap().unwrap();
    store.step_mail_upgrade(&seen, to).unwrap().unwrap();
}

const GOOD: [UpgradeMove; 3] = [
    UpgradeMove::Copy,
    UpgradeMove::Try { copy_ino: 7 },
    UpgradeMove::Proven { now: 1_000 },
];

async fn send(
    st: &Arc<AppState>,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let app = super::mailboxes::routes()
        .layer(tenant("t1"))
        .with_state(st.clone());
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        req = req.header("x-admin-token", token);
    }
    let req = req.body(axum::body::Body::from(body.to_string())).unwrap();
    json(app.oneshot(req).await.unwrap()).await
}

async fn post(st: &Arc<AppState>, body: Value) -> (StatusCode, Value) {
    send(st, Some("adm"), "POST", A, body).await
}

fn error(v: &Value) -> &str {
    v["error"].as_str().unwrap()
}

#[tokio::test]
async fn one_cut_short_by_a_restore_promises_no_copy() {
    let (st, _) = serving("mbx-upg-cut");
    assert_eq!(post(&st, j!({})).await.0, StatusCode::ACCEPTED);
    let held = plane(&st, "a");
    st.store.hold_restored_mail("a", &held.mbx_id, 1, 1, 1).unwrap();
    let on = st.store.mail_restore_through(&plane(&st, "a"), 2).unwrap();
    assert_eq!(on.unwrap().state, PlaneState::On);
    let (s, v) = post(&st, j!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(error(&v).contains("was cut short"), "{v}");
    assert!(error(&v).contains("If a mail disk from before"), "{v}");
}

/// `t1` owns the project, and is told no more than of a route there isn't.
#[tokio::test]
async fn only_the_operator_upgrades() {
    let (st, _) = serving("mbx-upg-who");
    let before = plane(&st, "a");
    for token in [None, Some(""), Some("t1"), Some("adm ")] {
        for method in ["GET", "POST"] {
            let (s, v) = send(&st, token, method, A, j!({})).await;
            assert_eq!((s, v), (StatusCode::NOT_FOUND, Value::Null), "{method}");
        }
    }
    assert_eq!(plane(&st, "a"), before);
}

#[tokio::test]
async fn it_begins_one_and_tells_how_it_goes() {
    let (st, _) = serving("mbx-upg-one");
    let (s, v) = send(&st, Some("adm"), "GET", A, j!({})).await;
    assert_eq!((s, v.get("upgrade")), (StatusCode::OK, Some(&Value::Null)));
    let (s, first) = post(&st, j!({"after_unix": 0})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(first["project_id"], "a");
    assert_eq!(first["state"], "upgrading");
    assert_eq!(first["upgrade"]["step"], "asked");
    let begun = plane(&st, "a").upgrade.unwrap().begun_unix;
    assert_eq!(first["upgrade"]["begun_unix"], begun);
    // At every step, and also with another word on the copy.
    let mut steps = GOOD.into_iter();
    for step in ["asked", "copying", "trying"] {
        for b in [
            j!({}),
            j!({"give_up_copy": true}),
            j!({"after_unix": begun}),
        ] {
            let was = plane(&st, "a");
            let (s, v) = post(&st, b).await;
            assert_eq!(
                (s, &v["upgrade"]["step"]),
                (StatusCode::ACCEPTED, &j!(step))
            );
            assert_eq!(plane(&st, "a"), was);
        }
        go(&st.store, steps.next().unwrap());
    }
    // The answer was lost, and it is asked again after the end.
    let (s, v) = post(&st, j!({"after_unix": 0, "give_up_copy": true})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(v["upgrade"]["step"], "kept");
    assert_eq!(v["upgrade"]["kept_until_unix"], 1_000 + 7 * 24 * 3600);
    let (_, all) = send(&st, Some("adm"), "GET", "/admin/mail/planes", j!({})).await;
    assert_eq!(all[0]["upgrade"], v["upgrade"]);
    assert_eq!(all[1].get("upgrade"), Some(&Value::Null));
}

/// Why, to the operator; to the project's owner nothing.
#[tokio::test]
async fn how_it_ended_is_the_operators_to_know() {
    let (st, _) = serving("mbx-upg-why");
    post(&st, j!({})).await;
    go(&st.store, UpgradeMove::Refused("no room"));
    let (_, v) = send(&st, Some("adm"), "GET", A, j!({})).await;
    let u = &v["upgrade"];
    assert_eq!((&u["step"], &u["why"]), (&j!("went_back"), &j!("no room")));
    assert_eq!((&u["refused"], &u["new_stays"]), (&j!(true), &j!(false)));
    let (s, v) = send(&st, None, "GET", "/projects/a/mail/plane", j!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!v.to_string().contains("no room") && v.get("upgrade").is_none());
    // It is no longer the last one the caller knows of only if it says so.
    let last = u["begun_unix"].as_u64().unwrap();
    let (_, v) = post(&st, j!({"after_unix": last - 1})).await;
    assert_eq!(v["upgrade"]["step"], "went_back");
    let (s, v) = post(&st, j!({"after_unix": last})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(v["upgrade"]["step"], "asked");
    for to in [
        UpgradeMove::Copy,
        UpgradeMove::Back("x"),
        UpgradeMove::Stays,
    ] {
        go(&st.store, to);
    }
    let (_, v) = send(&st, Some("adm"), "GET", A, j!({})).await;
    let u = &v["upgrade"];
    assert_eq!((&u["refused"], &u["new_stays"]), (&j!(false), &j!(true)));
}

#[tokio::test]
async fn a_kept_copy_is_given_up_only_by_word_and_never_in_vain() {
    let (st, versions) = serving("mbx-upg-copy");
    post(&st, j!({})).await;
    GOOD.into_iter().for_each(|to| go(&st.store, to));
    let kept = plane(&st, "a");
    *versions.newest.lock().unwrap() = Some(true);
    for b in [j!({}), j!({"give_up_copy": true})] {
        let (s, v) = post(&st, b).await;
        assert_eq!((s, &v["upgrade"]["step"]), (StatusCode::OK, &j!("kept")));
    }
    // Nor if nobody can tell.
    *versions.newest.lock().unwrap() = None;
    let (s, v) = post(&st, j!({"give_up_copy": true})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(error(&v).contains("no image"), "{v}");
    *versions.newest.lock().unwrap() = Some(false);
    let (s, v) = post(&st, j!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    for said in [
        "kept until 1970-01-08T00:16:40",
        "the mail as it was then",
        "--give-up-copy",
    ] {
        assert!(error(&v).contains(said), "{v}");
    }
    assert_eq!(plane(&st, "a"), kept);
    let (s, _) = post(&st, j!({"give_up_copy": true})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let now = plane(&st, "a").upgrade.unwrap();
    assert_eq!((now.step, now.kept_until_unix), (UpgradeStep::Asked, None));
}

#[tokio::test]
async fn what_cant_be_upgraded_is_refused_with_the_reason() {
    let (st, versions) = serving("mbx-upg-not");
    let nobody = "/admin/mail/planes/nobody/upgrade";
    for method in ["GET", "POST"] {
        let (s, v) = send(&st, Some("adm"), method, nobody, j!({})).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(error(&v).contains("no mailboxes"));
    }
    // A misspelt word isn't left out in silence.
    let (s, _) = post(&st, j!({"giveup_copy": true})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let b = plane(&st, "b");
    st.store.begin_mail_upgrade(&b, false, 1).unwrap();
    let (s, v) = post(&st, j!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(error(&v).contains("'b' isn't over"), "{v}");
    st.store
        .step_mailbox_plane(&plane(&st, "a"), PlaneStep::Failed("x"))
        .unwrap()
        .unwrap();
    // Said before its version is asked for, which may not be there to be read.
    *versions.newest.lock().unwrap() = None;
    let (s, v) = post(&st, j!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(error(&v).contains("'failed'"), "{v}");
}

/// Nobody would do it, and the gate would stay closed.
#[tokio::test]
async fn none_begins_where_nobody_would_drive_it() {
    let (st, _) = serving("mbx-upg-off");
    let mut st = Arc::into_inner(st).unwrap();
    st.mailboxes = false;
    let mut st = Arc::new(st);
    let before = plane(&st, "a");
    let off = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(post(&st, j!({})).await.0, off);
    let inner = Arc::get_mut(&mut st).unwrap();
    inner.mailboxes = true;
    inner.mail_versions = Default::default();
    assert_eq!(post(&st, j!({})).await.0, off);
    assert_eq!(plane(&st, "a"), before);
}

/// Another operator's upgrade begins while this one's version is looked at.
#[tokio::test]
async fn what_is_decided_on_an_older_look_is_decided_anew() {
    let begin = |s: &Store| {
        let seen = s.mailbox_plane("a").unwrap().unwrap();
        s.begin_mail_upgrade(&seen, false, 1).unwrap();
    };
    // It is at work: the image may say the new version already.
    for (newest, tag) in [(true, "mbx-upg-race"), (false, "mbx-upg-race2")] {
        let (st, versions) = serving(tag);
        *versions.newest.lock().unwrap() = Some(newest);
        *versions.during.lock().unwrap() = Some((st.store.clone(), Box::new(begin)));
        let (s, v) = post(&st, j!({})).await;
        assert_eq!(s, StatusCode::ACCEPTED);
        assert_eq!(v["upgrade"]["begun_unix"], 1);
    }
    // It is over already: its copy isn't the one that was given up.
    let (st, versions) = serving("mbx-upg-late");
    let mut once = Some(());
    let whole = move |s: &Store| {
        if once.take().is_some() {
            begin(s);
            GOOD.into_iter().for_each(|to| go(s, to));
        }
    };
    *versions.during.lock().unwrap() = Some((st.store.clone(), Box::new(whole)));
    let (s, v) = post(&st, j!({"give_up_copy": true, "after_unix": 0})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(v["upgrade"]["step"], "kept");
    // One that never stands still is let be.
    let (st, versions) = serving("mbx-upg-restless");
    let restless = |s: &Store| {
        for step in [PlaneStep::Starting, PlaneStep::On] {
            let seen = s.mailbox_plane("a").unwrap().unwrap();
            s.step_mailbox_plane(&seen, step).unwrap().unwrap();
        }
    };
    *versions.during.lock().unwrap() = Some((st.store.clone(), Box::new(restless)));
    let (s, v) = post(&st, j!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(error(&v).contains("try again"), "{v}");
}
