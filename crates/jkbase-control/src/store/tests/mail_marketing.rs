//! M2b marketing: the unsubscribe token, Undo, "all" and its exceptions, the re-subscribe queue
//! and its cap, confirmations' reach (none on tenant surfaces), the bulk-on-transactional flag —
//! the §8 marketing list, at the store.

use super::mail_send::*;
use super::*;
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, CheckResponse, ProviderEventKind, RefusalCode, Stream,
};
use jkbase_common::mail_marketing::{
    ConfirmApplied, ConfirmItem, ConfirmView, LookupResponse, Scope, UnsubResponse, UnsubVia,
};

const DAY: u64 = 86_400;

/// `sender`, with the marketing stream provisioned as the provision pass leaves it.
pub(super) fn mk_sender(store: &Store, p: &str, t: &str, host: &str) -> String {
    let secret = sender(store, p, t, host);
    let o = store.get_mail_outbound(p).unwrap().unwrap();
    let mut prov = store.get_mail_provisioned(&o.mail_id).unwrap().unwrap();
    prov.streams.push(Stream::Marketing);
    prov.provider_paused.insert(Stream::Marketing, false);
    prov.confirm_identity = Some(format!("unsub.{SUFFIX}"));
    store.put_mail_provisioned(&prov).unwrap();
    secret
}

pub(super) fn mk_req(secret: &str, to: &str, list: &str) -> AuthorizeRequest {
    mk_req_from(secret, "news@a.example.com", to, list)
}

fn mk_req_from(secret: &str, from: &str, to: &str, list: &str) -> AuthorizeRequest {
    let mut r = req(secret, from, &[to]);
    r.stream = Stream::Marketing;
    r.list = Some(list.into());
    r
}

/// The token the `List-Unsubscribe` header's HTTPS link carries.
fn token_of(a: &Authorization) -> String {
    let h = a
        .unsubscribe
        .as_ref()
        .expect("marketing carries the headers");
    let from = h.list_unsubscribe.find("/u/").unwrap() + 3;
    let to = from + h.list_unsubscribe[from..].find('>').unwrap();
    h.list_unsubscribe[from..to].to_string()
}

/// A marketing send to `to` on `list`, submitted at `now`. Returns its unsubscribe token.
fn mail(store: &Store, secret: &str, to: &str, list: &str, now: u64) -> String {
    mail_from(store, secret, "news@a.example.com", to, list, now)
}

pub(super) fn mail_from(store: &Store, secret: &str, from: &str, to: &str, list: &str, now: u64) -> String {
    let a = ok(authorize_at(
        store,
        &mk_req_from(secret, from, to, list),
        now,
    ));
    let pid = format!("prov-{}", a.send_id);
    store.submitted_mail_send(&a.send_id, to, &pid, now).unwrap();
    token_of(&a)
}

pub(super) fn unsub(store: &Store, token: &str, all: bool, now: u64) -> Option<String> {
    match store
        .record_unsubscribe(token, all, UnsubVia::Https, now)
        .unwrap()
    {
        UnsubResponse::Done { undo, .. } => undo,
        UnsubResponse::Unknown => panic!("token unknown"),
    }
}

fn gate(store: &Store, secret: &str, to: &str, list: &str, now: u64) -> Option<RefusalCode> {
    match authorize_at(store, &mk_req(secret, to, list), now) {
        jkbase_common::mail_edge::AuthorizeResponse::Authorized(a) => {
            store.release_mail_send(&a.send_id, now).unwrap();
            None
        }
        jkbase_common::mail_edge::AuthorizeResponse::Refused(f) => Some(f.code),
    }
}

pub(super) fn lease(store: &Store, now: u64) -> Vec<ConfirmItem> {
    store
        .lease_confirmations(
            100,
            &ConfirmCtx {
                now,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
            },
        )
        .unwrap()
}

/// Lease and send every confirmation due at `now`; returns them.
pub(super) fn send_confirms(store: &Store, now: u64) -> Vec<ConfirmItem> {
    let items = lease(store, now);
    for c in &items {
        let pid = format!("prov-{}", c.conf_id);
        assert_eq!(
            store.confirm_submitted(&c.conf_id, &pid, now).unwrap(),
            ReportOutcome::Applied
        );
    }
    items
}

pub(super) fn confirm_token(c: &ConfirmItem) -> String {
    c.link.rsplit('/').next().unwrap().to_string()
}

pub(super) fn mail_id(store: &Store, p: &str) -> String {
    store.get_mail_outbound(p).unwrap().unwrap().mail_id
}

#[test]
fn a_tampered_or_forged_token_names_nothing() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    assert!(matches!(
        store.lookup_unsub_token(&tok).unwrap(),
        LookupResponse::Found { ref list, .. } if list == "news"
    ));
    // Every one-character change: a different id (no row) or a MAC that no longer matches.
    let alphabet = "abcdefghijklmnopqrstuvwxyz234567";
    for i in 0..tok.len() {
        let mut t = tok.clone().into_bytes();
        let c = alphabet.bytes().find(|&c| c != t[i]).unwrap();
        t[i] = c;
        let t = String::from_utf8(t).unwrap();
        assert_eq!(
            store.lookup_unsub_token(&t).unwrap(),
            LookupResponse::Unknown,
            "{i}"
        );
        assert!(matches!(
            store
                .record_unsubscribe(&t, true, UnsubVia::Https, NOW)
                .unwrap(),
            UnsubResponse::Unknown
        ));
    }
    for t in ["", "x", &tok.to_uppercase(), &format!("{tok}a")] {
        assert_eq!(
            store.lookup_unsub_token(t).unwrap(),
            LookupResponse::Unknown
        );
    }
    assert_eq!(
        gate(&store, &a, "u@d.example", "news", NOW),
        None,
        "nothing recorded"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn undo_needs_the_nonce_and_a_replayed_token_cannot_revert() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    let nonce = unsub(&store, &tok, false, NOW).expect("an HTTPS unsubscribe offers Undo");
    assert_eq!(
        gate(&store, &a, "u@d.example", "news", NOW),
        Some(RefusalCode::Unsubscribed)
    );
    assert_eq!(
        gate(&store, &a, "u@d.example", "other", NOW),
        None,
        "list-scoped"
    );
    // Whoever else holds the token (a forwarded mail, a scanner) has no nonce to revert with.
    assert!(!store.undo_unsubscribe(&tok, "guess", NOW).unwrap());
    // Replaying the unsubscribe changes nothing and offers no new Undo.
    assert_eq!(unsub(&store, &tok, false, NOW + 1), None);
    // ...and it voided the outstanding one: the first nonce no longer works either.
    assert!(!store.undo_unsubscribe(&tok, &nonce, NOW + 2).unwrap());
    assert_eq!(
        gate(&store, &a, "u@d.example", "news", NOW + 2),
        Some(RefusalCode::Unsubscribed)
    );

    // A fresh one: undone within 10 minutes, once.
    let tok2 = mail(&store, &a, "v@d.example", "news", NOW);
    let n2 = unsub(&store, &tok2, false, NOW).unwrap();
    assert!(store.undo_unsubscribe(&tok2, &n2, NOW + 60).unwrap());
    assert!(
        !store.undo_unsubscribe(&tok2, &n2, NOW + 61).unwrap(),
        "single use"
    );
    assert_eq!(gate(&store, &a, "v@d.example", "news", NOW + 61), None);
    // Past 10 minutes it's too late.
    let n3 = unsub(&store, &tok2, false, NOW + 100).unwrap();
    assert!(!store.undo_unsubscribe(&tok2, &n3, NOW + 100 + 601).unwrap());
    // The mailto path never offers one.
    let tok4 = mail(&store, &a, "w@d.example", "news", NOW);
    assert!(matches!(
        store
            .record_unsubscribe(&tok4, false, UnsubVia::Mailto, NOW)
            .unwrap(),
        UnsubResponse::Done {
            changed: true,
            undo: None,
            ..
        }
    ));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn all_with_exceptions_and_a_newer_all_overrides_them() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    mail(&store, &a, "u@d.example", "deals", NOW);
    unsub(&store, &tok, true, NOW);
    for l in ["news", "deals", "a-list-not-sent-yet"] {
        assert_eq!(
            gate(&store, &a, "u@d.example", l, NOW),
            Some(RefusalCode::Unsubscribed),
            "{l}"
        );
    }
    // Re-subscribe to "deals" only: an exception under "all".
    store
        .queue_resub_request("a", "U@D.example", NOW + 10)
        .unwrap();
    let c = send_confirms(&store, NOW + 10)
        .pop()
        .expect("a confirmation");
    assert_eq!(c.to, "u@d.example");
    let ConfirmView::Valid { options, .. } =
        store.confirm_view(&confirm_token(&c), NOW + 20).unwrap()
    else {
        panic!("valid")
    };
    assert!(
        options
            .iter()
            .any(|o| o.scope == Scope::All && !o.exception)
    );
    assert!(
        options
            .iter()
            .any(|o| o.scope == Scope::List("deals".into()) && o.exception)
    );
    // A scope the page didn't offer is ignored.
    let lift = [
        Scope::List("deals".into()),
        Scope::List("never-offered".into()),
    ];
    assert_eq!(
        store
            .confirm_apply(&confirm_token(&c), &lift, NOW + 20)
            .unwrap(),
        ConfirmApplied::Applied {
            lifted: vec![Scope::List("deals".into())]
        }
    );
    assert_eq!(
        store
            .confirm_apply(&confirm_token(&c), &lift, NOW + 21)
            .unwrap(),
        ConfirmApplied::Invalid,
        "the link is spent"
    );
    assert_eq!(gate(&store, &a, "u@d.example", "deals", NOW + 30), None);
    assert_eq!(
        gate(&store, &a, "u@d.example", "news", NOW + 30),
        Some(RefusalCode::Unsubscribed)
    );
    // A newer "all" beats the older exception.
    let tok2 = mail(&store, &a, "u@d.example", "deals", NOW + 40);
    unsub(&store, &tok2, true, NOW + 50);
    assert_eq!(
        gate(&store, &a, "u@d.example", "deals", NOW + 60),
        Some(RefusalCode::Unsubscribed)
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_cap_queues_the_excess_and_the_window_is_spent_only_on_send() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let who: Vec<String> = (0..22).map(|i| format!("u{i}@d.example")).collect();
    for w in &who {
        let tok = mail(&store, &a, w, "news", NOW);
        unsub(&store, &tok, false, NOW);
    }
    // Never mailed, or not unsubscribed: nothing to confirm, nothing queued.
    store
        .queue_resub_request("a", "stranger@d.example", NOW)
        .unwrap();
    for w in &who[..21] {
        store.queue_resub_request("a", w, NOW + 1).unwrap();
        store.queue_resub_request("a", w, NOW + 1).unwrap(); // a repeat is one entry
    }
    // A transient failure gives the address back without spending its 30-day allowance.
    let first = lease(&store, NOW + 2);
    assert_eq!(first.len(), 20, "max(20, 1% of 22) a day");
    assert_eq!(first[0].to, who[0], "in arrival order");
    for c in &first[1..] {
        store.confirm_failed(&c.conf_id, false, NOW + 2).unwrap();
    }
    store
        .confirm_submitted(&first[0].conf_id, "prov-c0", NOW + 2)
        .unwrap();
    let sent = send_confirms(&store, NOW + 3);
    assert_eq!(
        sent.len(),
        19,
        "the cap counts what went out, not what was tried"
    );
    assert_eq!(sent[0].to, who[1]);
    assert!(lease(&store, NOW + 4).is_empty(), "the 21st waits");
    // The 21st goes the next day: excess is queued, never dropped.
    let next = send_confirms(&store, NOW + 2 + DAY);
    assert_eq!(
        next.iter().map(|c| c.to.as_str()).collect::<Vec<_>>(),
        vec![who[20].as_str()]
    );

    // Asking again inside the 30 days queues behind the window and holds back nobody: a request
    // made after it, from an address with no window, goes first.
    let d2 = NOW + 3 * DAY;
    store.queue_resub_request("a", &who[0], d2).unwrap();
    store.queue_resub_request("a", &who[21], d2 + 1).unwrap();
    let due = send_confirms(&store, d2 + 2);
    assert_eq!(
        due.iter().map(|c| c.to.as_str()).collect::<Vec<_>>(),
        vec![who[21].as_str()]
    );
    assert!(lease(&store, NOW + 2 + 30 * DAY - 1).is_empty());
    let due = send_confirms(&store, NOW + 2 + 30 * DAY);
    assert_eq!(
        due.iter().map(|c| c.to.as_str()).collect::<Vec<_>>(),
        vec![who[0].as_str()]
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_cap_follows_reach() {
    let mk = |reach| MkState {
        reach_30d: reach,
        ..Default::default()
    };
    assert_eq!(mk(0).cap(), 20);
    assert_eq!(mk(2_099).cap(), 20);
    assert_eq!(mk(2_100).cap(), 21);
    assert_eq!(mk(500_000).cap(), 5_000);
}

#[test]
fn a_paused_marketing_stream_holds_the_queue() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    store.queue_resub_request("a", "u@d.example", NOW).unwrap();
    store
        .pause_mail_outbound("a", Some(Stream::Marketing), "", NOW)
        .unwrap();
    assert!(lease(&store, NOW + 1).is_empty());
    store
        .unpause_mail_outbound("a", Some(Stream::Marketing), NOW + 2)
        .unwrap();
    assert_eq!(lease(&store, NOW + 3).len(), 1, "held, not dropped");
    let _ = std::fs::remove_file(&path);
}

/// A refused confirmation is dropped only if the refusal is about it: not while the provider has the
/// stream paused, nor for some minutes after it was resumed. Those tries are spaced, and end.
#[test]
fn a_confirmation_refused_around_a_pause_is_kept() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    store.queue_resub_request("a", "u@d.example", NOW).unwrap();
    let paused = |on: bool, t: u64| {
        let id = mail_id(&store, "a");
        let mut p = store.get_mail_provisioned(&id).unwrap().unwrap();
        p.pause_confirmed(Stream::Marketing, on, t);
        store.put_mail_provisioned(&p).unwrap();
    };
    // Leased and refused at `t`, if one is due then.
    let refused = |t: u64| {
        let due = lease(&store, t).pop();
        let told = due.map(|c| store.confirm_failed(&c.conf_id, true, t).unwrap());
        told == Some(ReportOutcome::Applied)
    };
    let overtaken = lease(&store, NOW + 1).pop().unwrap().conf_id;
    paused(true, NOW + 2);
    store.confirm_failed(&overtaken, true, NOW + 3).unwrap();
    paused(false, NOW + 10);
    // The edge asks every minute.
    let tries = (0..60).filter(|n| refused(NOW + 20 + n * 60)).count();
    assert!((3..=8).contains(&tries), "{tries}");
    assert!(
        lease(&store, NOW + 2 * 3600).is_empty(),
        "dropped in the end"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_confirmation_complaint_blocks_confirmations_and_reaches_no_tenant_surface() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let b = mk_sender(&store, "b", "t2", "b.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    let id = mail_id(&store, "a");
    let before = store.list_tenant_mail_events(&id, 0, 100).unwrap();
    store.queue_resub_request("a", "u@d.example", NOW).unwrap();
    let c = send_confirms(&store, NOW).pop().unwrap();
    let complaint = event(
        "n-conf",
        &format!("prov-{}", c.conf_id),
        ProviderEventKind::Complaint {
            recipients: vec!["u@d.example".into()],
        },
    );
    store.apply_mail_event(&complaint, NOW + 5).unwrap();
    // Not the tenant's: no event, no suppression.
    assert_eq!(store.list_tenant_mail_events(&id, 0, 100).unwrap(), before);
    assert!(store.list_mail_suppressions("a").unwrap().is_empty());
    // jkbase sends that address no more confirmations, for any project.
    let tb = mail_from(
        &store,
        &b,
        "news@b.example.com",
        "u@d.example",
        "news",
        NOW + 6,
    );
    unsub(&store, &tb, false, NOW + 6);
    store
        .queue_resub_request("b", "u@d.example", NOW + 40 * DAY)
        .unwrap();
    store
        .queue_resub_request("a", "u@d.example", NOW + 40 * DAY)
        .unwrap();
    assert!(lease(&store, NOW + 40 * DAY).is_empty());
    // The admin digest names the project it was for.
    let d = store.mail_admin_digest(NOW + 6).unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].project_id.as_str(), d[0].confirmation_complaints_24h),
        ("a", 1)
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn one_body_to_over_fifty_recipients_flags_the_transactional_stream() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let rcpts = |from: usize, n: usize| -> Vec<String> {
        (from..from + n)
            .map(|i| format!("u{i}@d.example"))
            .collect()
    };
    let send = |to: Vec<String>, hash: &str| {
        let to: Vec<&str> = to.iter().map(String::as_str).collect();
        let mut r = req(&a, "hi@a.example.com", &to);
        r.body_hash = Some(hash.into());
        ok(authorize(&store, &r));
    };
    let h1 = "0123456789abcdef0123456789abcdef";
    send(rcpts(0, 30), h1);
    send(rcpts(30, 20), h1);
    send(rcpts(50, 40), "fedcba9876543210fedcba9876543210");
    assert!(
        store.mail_admin_digest(NOW).unwrap().is_empty(),
        "50 is not over 50"
    );
    send(rcpts(90, 1), h1);
    let d = store.mail_admin_digest(NOW).unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].flags.len(), 1);
    assert_eq!(d[0].flags[0].kind, "bulk_on_transactional");
    send(rcpts(91, 5), h1);
    assert_eq!(
        store.mail_admin_digest(NOW).unwrap()[0].flags.len(),
        1,
        "raised once a day"
    );
    // It's a flag for an admin, never a refusal.
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_re_created_project_sees_none_of_the_old_events() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    let old = mail_id(&store, "a");
    assert_eq!(
        store.list_tenant_mail_events(&old, 0, 100).unwrap().len(),
        1
    );
    assert!(store.delete_mail_outbound("a").unwrap());
    store
        .request_mail_outbound("a", "t1", "again", NOW + 1)
        .unwrap();
    let new = mail_id(&store, "a");
    assert_ne!(new, old);
    assert!(
        store
            .list_tenant_mail_events(&new, 0, 100)
            .unwrap()
            .is_empty()
    );
    // Nor the old tokens: the slug's new approval starts with no unsubscribe history.
    assert_eq!(
        store.lookup_unsub_token(&tok).unwrap(),
        LookupResponse::Unknown
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_unsubscribe_stops_a_send_already_in_the_spool() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    // Authorized (spooled, not yet sent), then the recipient leaves from an earlier message.
    let held = ok(authorize_at(
        &store,
        &mk_req(&a, "u@d.example", "news"),
        NOW + 1,
    ));
    let other = ok(authorize_at(
        &store,
        &mk_req(&a, "u@d.example", "offers"),
        NOW + 1,
    ));
    assert!(matches!(
        store.check_mail_send(&held.send_id, SUFFIX, NOW).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    unsub(&store, &tok, false, NOW + 2);
    assert!(matches!(
        store.check_mail_send(&held.send_id, SUFFIX, NOW).unwrap(),
        CheckResponse::Drop { .. }
    ));
    // Only the list it left.
    assert!(matches!(
        store.check_mail_send(&other.send_id, SUFFIX, NOW).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_event_cursor_survives_a_quiet_month() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let m = mail_id(&store, "a");
    let tok = mail(&store, &a, "u1@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    let first = store.list_tenant_mail_events(&m, 0, 100).unwrap();
    let last = first.last().unwrap().seq;
    // Thirty quiet days: the sweep empties the outbox.
    let later = NOW + 31 * DAY;
    store.gc_mail_ledger(later).unwrap();
    assert!(
        store
            .list_tenant_mail_events(&m, 0, 100)
            .unwrap()
            .is_empty()
    );
    let tok = mail(&store, &a, "u2@d.example", "news", later);
    unsub(&store, &tok, false, later + 1);
    let next = store.list_tenant_mail_events(&m, last, 100).unwrap();
    assert_eq!(
        next.len(),
        1,
        "a consumer resuming after {last} sees the new event"
    );
    assert!(next[0].seq > last);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn reach_counts_an_address_once_across_its_window() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let m = mail_id(&store, "a");
    let reach = |store: &Store| {
        let txn = store.db.begin_write().unwrap();
        Store::get_mk_in(&txn, &m).unwrap().unwrap().reach_30d
    };
    mail(&store, &a, "u@d.example", "news", NOW);
    // Mailed again after 30 days, before the sweep ran: still one address.
    mail(&store, &a, "u@d.example", "news", NOW + 31 * DAY);
    assert_eq!(reach(&store), 1);
    store.gc_mail_ledger(NOW + 31 * DAY + 1).unwrap();
    assert_eq!(
        reach(&store),
        1,
        "its row moved to the new send; the sweep keeps it"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_expired_lease_is_void_before_the_entry_is_leased_again() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let tok = mail(&store, &a, "u@d.example", "news", NOW);
    unsub(&store, &tok, false, NOW);
    store
        .queue_resub_request("a", "u@d.example", NOW + 1)
        .unwrap();
    let first = lease(&store, NOW + 2);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].lease_until, Some(NOW + 2 + CONFIRM_LEASE_SECS));
    // Nothing reported in time: the entry is leased again, and the old lease is gone for good.
    let again = lease(&store, NOW + 3 + CONFIRM_LEASE_SECS);
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].conf_id, first[0].conf_id);
    assert_eq!(
        store
            .confirm_submitted(&first[0].conf_id, "prov-late", NOW + 4 + CONFIRM_LEASE_SECS)
            .unwrap(),
        ReportOutcome::Rejected,
        "a late report of the void lease starts no window"
    );
    assert_eq!(
        store
            .confirm_view(&confirm_token(&first[0]), NOW + 5)
            .unwrap(),
        ConfirmView::Invalid
    );
    assert_eq!(
        store
            .confirm_submitted(&again[0].conf_id, "prov-2", NOW + 4 + CONFIRM_LEASE_SECS)
            .unwrap(),
        ReportOutcome::Applied
    );
    let _ = std::fs::remove_file(&path);
}
