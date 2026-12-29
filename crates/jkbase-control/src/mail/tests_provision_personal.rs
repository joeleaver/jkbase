//! The `personal` stream's part of the provisioning pass: made for a project with mailboxes alone,
//! never in the apps' way, ready only once verified, and taken along by a teardown.

use super::dkim::Selector;
use super::provision::*;
use super::provision_personal::RECHECK_VERIFIED_SECS;
use super::tests_provision::{Recorder, approved, key, tmp};
use crate::store::{MailProvisioned, PlaneEnable, PlaneStep, Store};
use jkbase_common::mail_edge::Stream;
use std::sync::atomic::Ordering::SeqCst;

const A: &str = "a.example.com";
const PERSONAL: Option<Stream> = Some(Stream::Personal);

struct T {
    store: Store,
    rec: Recorder,
    path: std::path::PathBuf,
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl T {
    /// Project `a` on [`A`], approved, its app streams at the provider. No mailboxes yet.
    async fn new() -> Self {
        let (store, path) = tmp();
        approved(&store, "a", "t1", A);
        let t = Self {
            store,
            rec: Recorder::default(),
            path,
        };
        t.pass(10).await;
        t
    }

    /// The same with its mailboxes on.
    async fn on() -> Self {
        let t = Self::new().await;
        t.enable("a", "t1");
        t
    }

    fn enable(&self, p: &str, t: &str) {
        let r = self.store.enable_mailboxes(p, t, 1 << 20, 1).unwrap();
        assert!(matches!(r, PlaneEnable::Enabled(_)));
    }

    /// Its mail server doesn't come up.
    fn broken(&self) {
        let seen = self.store.mailbox_plane("a").unwrap().unwrap();
        let step = PlaneStep::Failed("no disk");
        self.store.step_mailbox_plane(&seen, step).unwrap().unwrap();
    }

    /// One pass of a build that runs mailboxes: the calls that went through.
    async fn pass(&self, now: u64) -> Vec<String> {
        self.pass_as(true, now).await
    }

    async fn pass_as(&self, mailboxes: bool, now: u64) -> Vec<String> {
        self.report(mailboxes, now).await;
        self.rec.take()
    }

    async fn report(&self, mailboxes: bool, now: u64) -> ProvisionReport {
        let r = provision_pass(&self.store, &self.rec, mailboxes, now).await;
        r.unwrap()
    }

    fn row(&self) -> MailProvisioned {
        let mut rows = self.store.list_mail_provisioned().unwrap();
        rows.retain(|r| r.project_id == "a");
        rows.pop().unwrap()
    }

    fn tenant(&self, s: Stream) -> String {
        let o = self.store.get_mail_outbound("a").unwrap().unwrap();
        o.provider_tenant(s)
    }

    fn ps(&self) -> String {
        self.tenant(Stream::Personal)
    }

    fn fail(&self, what: &str) {
        *self.rec.fail.lock().unwrap() = Some(what.into());
    }

    fn heal(&self) {
        *self.rec.fail.lock().unwrap() = None;
    }

    fn gone(&self, what: &str) {
        *self.rec.gone.lock().unwrap() = Some(what.into());
    }

    /// What making the stream takes, in order.
    fn made(&self) -> Vec<String> {
        let ps = self.ps();
        vec![
            format!("ensure_tenant {ps}"),
            format!("set_paused {ps} false"),
            format!("associate {ps} {A}"),
            format!("identity_verified {A}"),
        ]
    }
}

fn names_personal(row: &MailProvisioned) -> bool {
    serde_json::to_string(row).unwrap().contains("personal")
}

/// The switch off, or no mailboxes, or mailboxes that are gone: a new project's calls and row are
/// the ones they were before the stream.
#[tokio::test]
async fn without_mailboxes_nothing_is_made_called_or_written() {
    let mut seen = Vec::new();
    for (build, plane, gone) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let (store, path) = tmp();
        approved(&store, "a", "t1", A);
        let t = T {
            store,
            rec: Recorder::default(),
            path,
        };
        if plane {
            t.enable("a", "t1");
        }
        if gone {
            assert!(t.store.delete_mailbox_plane("a", 2).unwrap());
        }
        let calls = t.pass_as(build, 10).await;
        assert!(!names_personal(&t.row()), "{:?}", t.row());
        let id = t.row().mail_id;
        seen.push(calls.join("\n").replace(&id, "ID"));
        assert_eq!(t.report(build, 11).await, ProvisionReport::default());
        t.store.revoke_mail("a", "", 12).unwrap();
        let calls = t.pass_as(build, 12).await.join("\n");
        assert!(!calls.contains("-ps"), "{calls}");
    }
    assert!(seen[0].contains("ensure_tenant prj-ID-tx") && !seen[0].contains("-ps"));
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
}

/// Its own calls come after everybody's app mail, once; the apps' stay as they were.
#[tokio::test]
async fn mailboxes_bring_the_stream_once() {
    let t = T::new().await;
    approved(&t.store, "b", "t2", "b.example.com");
    t.enable("a", "t1");
    let calls = t.pass(11).await;
    let split = calls.len() - t.made().len();
    assert_eq!(calls[split..], t.made());
    assert!(split > 0 && !calls[..split].join("\n").contains("-ps"));
    assert!(t.row().personal_ready(A));
    assert_eq!(t.report(true, 12).await, ProvisionReport::default());
    assert!(t.rec.take().is_empty());
}

/// Paused before anything could go out on it; and a project can't lift that by what is its own to
/// do: asking again, and its mailboxes off and on.
#[tokio::test]
async fn it_starts_paused_and_the_project_cannot_lift_it() {
    let t = T::on().await;
    t.store.pause_mail_outbound("a", PERSONAL, "", 11).unwrap();
    let calls = t.pass(12).await;
    let ps = t.ps();
    assert_eq!(calls[1], format!("set_paused {ps} true"));
    t.store.request_mail_outbound("a", "t1", "", 13).unwrap();
    t.store.delete_mailbox_plane("a", 13).unwrap();
    t.enable("a", "t1");
    assert!(t.pass(14).await.is_empty());
    let o = t.store.get_mail_outbound("a").unwrap().unwrap();
    assert!(o.pause_for(Stream::Personal).is_some());
    t.store.unpause_mail_outbound("a", PERSONAL, 15).unwrap();
    assert_eq!(t.pass(16).await, [format!("set_paused {ps} false")]);
}

/// Not verified, or no answer: not ready, and asked again. No answer later doesn't undo it.
#[tokio::test]
async fn ready_once_the_provider_has_verified_it() {
    let t = T::on().await;
    t.rec.unverified.store(true, SeqCst);
    t.pass(11).await;
    assert!(!t.row().personal_ready(A));
    let ask = [format!("identity_verified {A}")];
    assert_eq!(t.pass(12).await, ask);
    assert!(!t.row().personal_ready(A));
    t.rec.unverified.store(false, SeqCst);
    t.fail("identity_verified");
    assert_eq!(t.report(true, 13).await.failed, 1);
    assert!(!t.row().personal_ready(A));
    t.heal();
    assert_eq!(t.pass(14).await, ask);
    assert!(t.row().personal_ready(A));

    let again = 14 + RECHECK_VERIFIED_SECS;
    assert!(t.pass(again - 1).await.is_empty());
    t.fail("identity_verified");
    assert_eq!(t.report(true, again).await.failed, 1);
    assert!(t.row().personal_ready(A));
    t.heal();
    t.rec.unverified.store(true, SeqCst);
    assert_eq!(t.pass(again + 1).await, ask);
    assert!(!t.row().personal_ready(A));
    assert!(t.row().identities.contains_key(A), "app mail goes on");
}

/// Its key switched, the identity counts again only once it is verified with the new one.
#[tokio::test]
async fn a_new_key_is_verified_again() {
    let t = T::on().await;
    t.pass(11).await;
    let dom_id = t.row().identities[A].dom_id.clone();
    let next = key(Selector::Jk2, "k2");
    t.store.start_dkim_rotation("a", A, next).unwrap();
    t.store
        .mark_dkim_pending_visible(&dom_id, "pub-k2", 100)
        .unwrap();
    t.rec.unverified.store(true, SeqCst);
    let switch = 100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS;
    let calls = t.pass(switch).await;
    let ask = format!("identity_verified {A}");
    assert_eq!(calls, [format!("set_signing_key {A} pub-k2"), ask]);
    assert!(!t.row().personal_ready(A));
    t.rec.unverified.store(false, SeqCst);
    t.pass(switch + 1).await;
    assert!(t.row().personal_ready(A));
}

/// Whatever call of the stream's own fails, the apps get a new domain, and the stream is finished
/// once the provider is well.
#[tokio::test]
async fn its_trouble_is_not_the_apps() {
    const B: &str = "b.example.com";
    for call in ["ensure_tenant", "set_paused", "associate"] {
        let t = T::on().await;
        approved(&t.store, "a", "t1", B);
        let ps = t.ps();
        t.fail(&format!("{call} {ps}"));
        t.pass(11).await;
        let row = t.row();
        assert!(row.identities.contains_key(B), "{call}");
        assert!(!row.personal_ready(A) && !row.personal_ready(B), "{call}");
        t.heal();
        t.pass(12).await;
        let row = t.row();
        assert!(row.personal_ready(A) && row.personal_ready(B), "{call}");
        // And one that was there all along can't keep out a later domain either.
        approved(&t.store, "a", "t1", "c.example.com");
        t.fail(&format!("associate {ps}"));
        t.pass(13).await;
        assert!(t.row().identities.contains_key("c.example.com"));
    }
}

/// A revoke removes whatever may be there: all of it, or a tenant whose making failed halfway.
#[tokio::test]
async fn a_revoke_takes_it_along() {
    for failed in [None, Some("ensure_tenant"), Some("associate")] {
        for build in [true, false] {
            let t = T::on().await;
            let ps = t.ps();
            if let Some(call) = failed {
                t.fail(&format!("{call} {ps}"));
            }
            t.pass(11).await;
            t.heal();
            t.store.revoke_mail("a", "", 12).unwrap();
            let calls = t.pass_as(build, 13).await;
            let at = |c: String| calls.iter().position(|x| *x == c).expect(&c);
            let out = at(format!("dissociate {ps} {A}"));
            assert!(out < at(format!("delete_identity {A}")));
            at(format!("delete_tenant {ps}"));
            assert!(t.store.list_mail_provisioned().unwrap().is_empty());
        }
    }
}

/// A teardown that stops halfway, then the approval back: its identity left the tenant, so it is
/// put back and asked about before a letter goes.
#[tokio::test]
async fn a_teardown_cut_short_leaves_nothing_ready() {
    for cut in ["delete_identity", "delete_tenant"] {
        let t = T::on().await;
        t.pass(11).await;
        t.store.revoke_mail("a", "", 12).unwrap();
        t.fail(cut);
        t.pass(13).await;
        let row = t.row();
        assert!(!row.personal_ready(A));
        // Nor for the apps: the identity is in no tenant now, or the first tenant is half gone.
        match cut {
            "delete_identity" => assert_eq!(row.identities[A].dom_id, ""),
            _ => assert!(!row.takes(Stream::Transactional)),
        }
        t.heal();
        t.store.approve_mail("a", "", 14).unwrap();
        t.enable("a", "t1");
        let calls = t.pass(15).await;
        for s in Stream::ALL {
            assert!(calls.contains(&format!("associate {} {A}", t.tenant(s))));
            assert!(t.row().takes(s));
        }
        assert!(t.row().personal_ready(A));
        assert_ne!(t.row().identities[A].dom_id, "");
    }
}

/// The provider lost the tenant: made again, with every domain, and paused before it is used.
#[tokio::test]
async fn a_lost_tenant_is_made_again() {
    for broken in [false, true] {
        let t = T::on().await;
        t.pass(11).await;
        if broken {
            t.broken();
        }
        let ps = t.ps();
        t.store.pause_mail_outbound("a", PERSONAL, "", 12).unwrap();
        t.gone(&format!("set_paused {ps}"));
        assert_eq!(t.report(true, 13).await.failed, 1);
        let row = t.row();
        assert!(!row.streams.contains(&Stream::Personal) && !row.personal_ready(A));
        let mut made = t.made();
        made[1] = format!("set_paused {ps} true");
        assert_eq!(t.pass(14).await, made);
    }
}

/// The provider lost the identity: every stream gets it again.
#[tokio::test]
async fn a_lost_identity_is_made_again() {
    for broken in [false, true] {
        let t = T::on().await;
        t.pass(11).await;
        if broken {
            t.broken();
        }
        t.gone("identity_verified");
        let later = 11 + RECHECK_VERIFIED_SECS;
        assert_eq!(t.report(true, later).await.failed, 1);
        assert!(!t.row().identities.contains_key(A));
        let calls = t.pass(later + 1).await;
        for s in Stream::ALL {
            let put = format!("associate {} {A}", t.tenant(s));
            assert!(calls.contains(&put), "{put}: {calls:?}");
        }
        assert!(t.row().personal_ready(A));
    }
}

/// The project's plane gone, or mailboxes off in the build: what was made stays until a teardown, a
/// pause still reaches the provider, and nothing new is made.
#[tokio::test]
async fn what_was_made_is_kept_and_can_be_paused() {
    for build in [true, false] {
        let t = T::on().await;
        t.pass(11).await;
        if build {
            t.store.delete_mailbox_plane("a", 12).unwrap();
        }
        assert!(t.pass_as(build, 13).await.is_empty());
        assert!(t.row().personal_ready(A));
        t.store.pause_mail_outbound("a", PERSONAL, "", 14).unwrap();
        let ps = t.ps();
        let paused = t.pass_as(build, 15).await;
        assert_eq!(paused, [format!("set_paused {ps} true")]);
        approved(&t.store, "a", "t1", "b.example.com");
        let calls = t.pass_as(build, 16).await.join("\n");
        assert!(calls.contains("ensure_identity b.") && !calls.contains("-ps"));
    }
}

/// A build that reads the stream but doesn't know what is ready rewrites the row without it:
/// letters wait, and this build then sees to it again.
#[tokio::test]
async fn an_older_build_reads_and_rewrites_the_row() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Older {
        mail_id: String,
        project_id: String,
        streams: Vec<Stream>,
        identities: std::collections::BTreeMap<String, crate::store::ProvisionedIdentity>,
        provider_paused: std::collections::BTreeMap<Stream, bool>,
    }
    for broken in [false, true] {
        let t = T::on().await;
        t.pass(11).await;
        if broken {
            t.broken();
        }
        let old: Older = serde_json::from_str(&serde_json::to_string(&t.row()).unwrap()).unwrap();
        assert!(old.streams.contains(&Stream::Personal));
        let row = serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
        t.store.put_mail_provisioned(&row).unwrap();
        assert!(!t.row().personal_ready(A));
        assert_eq!(t.pass(12).await, t.made()[2..]);
        assert!(t.row().personal_ready(A));
    }
}

/// A mail server that never came up has handed over no letter: nothing is made for it.
#[tokio::test]
async fn a_failed_plane_is_no_reason_to_begin() {
    let t = T::on().await;
    t.broken();
    assert!(t.pass(11).await.is_empty());
    assert!(!names_personal(&t.row()));
}
