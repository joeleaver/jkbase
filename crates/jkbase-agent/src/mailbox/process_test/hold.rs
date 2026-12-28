//! A restored disk's server holds its queue from its first moment until the host lifts it (design §7),
//! with the shipped settings, the facts and the start the VM has.

use super::harness::*;
use super::management::{Way, settle, wanted};
use jkbase_mail_admin::{
    Access, AllMailboxes, OutsideLetter, cancel_outside, clear_parked, renew_inside,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;

pub(super) const FRIEND: &str = "friend@elsewhere.example";
const LATE: &str = "late@elsewhere.example";
pub(super) const BOB: &str = "bob@customer.example";
/// Of a letter that goes to Bob too.
const OTHER: &str = "other@elsewhere.example";
const PAST: &str = "2026-01-01T00:00:00Z";

/// Stands in for the host's relay: counts who comes, and hangs up.
pub(super) async fn relay() -> Arc<AtomicUsize> {
    let came = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind((HOST, 587)).await.unwrap();
    let count = came.clone();
    // Ends with the test's runtime.
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    came
}

pub(super) async fn send(user: &Mailbox, subject: &str, to: &[&str]) {
    let mut c = Line::submission_as(user).await;
    let from = &user.address;
    let letter = format!("From: {from}\r\nSubject: {subject}\r\n\r\nHello\r\n.");
    let to = to.iter().map(|to| (format!("RCPT TO:<{to}>"), "250"));
    let commands = std::iter::once((format!("MAIL FROM:<{from}>"), "250"))
        .chain(to)
        .chain([("DATA".into(), "354"), (letter, "250")]);
    for (command, code) in commands {
        let said = c.smtp(&command).await;
        assert!(said.starts_with(code), "{command}: {said}");
    }
}

pub(super) async fn waiting(mail: &Mail) -> Vec<Value> {
    let ids = mail.manage("x:QueuedMessage/query", json!({})).await["ids"].clone();
    let got = mail.manage("x:QueuedMessage/get", json!({"ids": ids}));
    got.await["list"].as_array().unwrap().clone()
}

/// The letter to these alone.
pub(super) async fn waits_for(mail: &Mail, to: &[&str]) -> Value {
    let all = waiting(mail).await;
    let is = |l: &&Value| {
        let of = l["recipients"].as_object().unwrap();
        of.len() == to.len() && to.iter().all(|to| of.contains_key(*to))
    };
    let found = all.iter().find(is);
    found.unwrap_or_else(|| panic!("{to:?} in {all:?}")).clone()
}

/// The recipients of each of these.
async fn by_id(mail: &Mail, ids: &[Value]) -> Vec<Value> {
    let all = waiting(mail).await;
    let of = |id: &Value| all.iter().find(|l| l["id"] == *id).unwrap()["recipients"].clone();
    ids.iter().map(of).collect()
}

pub(super) async fn room(mail: &Mail, user: &Mailbox, bytes: u64) {
    let quota = json!({"quotas": {"maxDiskQuota": bytes}});
    let change = json!({"update": {&user.account_id: quota}});
    mail.manage("x:Account/set", change).await;
}

/// The letter to these is due since long ago, as in a copy; with `ends`, it expired too.
pub(super) async fn make_old(mail: &Mail, all: &[&str], ends: bool) {
    let letter = waits_for(mail, all).await;
    let mut patch = json!({});
    for to in all {
        let at = |field: &str| format!("recipients/{to}/{field}");
        patch[at("retryDue")] = PAST.into();
        patch[at("notifyDue")] = PAST.into();
        if ends {
            patch[at("expires")] = json!({"@type": "Ttl", "expiresAt": PAST});
        }
    }
    let id = letter["id"].as_str().unwrap();
    mail.manage("x:QueuedMessage/set", json!({"update": {id: patch}}))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn nothing_leaves_a_restored_disk_until_the_host_says_so() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let alice = mail.make_mailbox("alice", "customer.example").await;
    let carol = mail.make_mailbox("carol", "customer.example").await;
    let bob = mail.make_mailbox("bob", "customer.example").await;
    let relay = relay().await;
    room(&mail, &bob, 1).await;
    // Refused by the relay and by the full mailbox, so they wait, as in a copy.
    send(&alice, "due", &[FRIEND]).await;
    send(&alice, "expired", &[LATE]).await;
    send(&alice, "ours", &[BOB]).await;
    send(&alice, "both", &[BOB, OTHER]).await;
    for (all, to) in [
        (&[FRIEND][..], FRIEND),
        (&[LATE], LATE),
        (&[BOB, OTHER], OTHER),
        (&[BOB, OTHER], BOB),
    ] {
        for _ in 0..80 {
            let is = waits_for(&mail, all).await["recipients"][to]["status"]["@type"].clone();
            if is == "TemporaryFailure" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    mail.stop().await;

    // The disk is put back. The after-restore run comes first, then the start.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap();
    let restored_at = now.as_micros() as u64;
    mail.facts.restored_at = Some(restored_at);
    mail.facts.hold_queue = true;
    mail.prepare().await.unwrap();
    let came = relay.load(Ordering::Relaxed);
    assert!(came > 0, "the relay was asked while nothing was held");
    mail.serve().await;
    // As old as a copy's are. Room for Bob: nothing but the hold keeps his letter.
    room(&mail, &bob, 10 << 20).await;
    for (all, ends) in [
        (&[FRIEND][..], false),
        (&[LATE], true),
        (&[BOB], true),
        (&[BOB, OTHER], true),
    ] {
        make_old(&mail, all, ends).await;
    }
    // Started again on that queue: this is the first moment of a restored one.
    mail.stop().await;
    mail.prepare().await.unwrap();
    mail.serve().await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    let asked = relay.load(Ordering::Relaxed);
    assert_eq!((asked, waiting(&mail).await.len()), (came, 4));
    assert!(letters(&alice).await.is_empty(), "no notice of any kind");
    assert!(letters(&bob).await.is_empty());

    // What the driver does in the hold. Reconciling comes last here: it shuts out the mailboxes
    // this test made itself.
    let way = Way::whole();
    let client = way.client(&mail);
    let table = [
        wanted(1, "alice@customer.example", &[], Access::Open),
        wanted(2, BOB, &[], Access::Open),
        wanted(3, "carol@customer.example", &[], Access::Open),
    ];
    let table = AllMailboxes::of_rows(table.map(Ok::<_, ()>)).unwrap();
    let mut listed = Vec::new();
    let mut list = |letters: Arc<Vec<OutsideLetter>>| {
        listed.extend(letters.to_vec());
        std::future::ready(Ok(()))
    };
    let done = cancel_outside(&client, &table, restored_at, &mut list).await;
    let done = done.unwrap();
    assert_eq!((done.letters, done.parked), (3, 1));
    let parked = waits_for(&mail, &[BOB, OTHER]).await["recipients"][OTHER].clone();
    let now = chrono::Utc::now();
    assert_eq!(renew_inside(&client, &table, now).await.unwrap(), 2);
    assert_eq!(renew_inside(&client, &table, now).await.unwrap(), 0);
    // It is on the disk: the next start of a hold finds it so, and nothing is due in it.
    // By id: a later letter goes to Bob alone too.
    let mut ids = Vec::new();
    for all in [&[BOB][..], &[BOB, OTHER]] {
        ids.push(waits_for(&mail, all).await["id"].clone());
    }
    let renewed = by_id(&mail, &ids).await;
    for bob in [&renewed[0][BOB], &renewed[1][BOB]] {
        for ends in [&bob["notifyDue"], &bob["expires"]["expiresAt"]] {
            let ends: chrono::DateTime<chrono::Utc> = ends.as_str().unwrap().parse().unwrap();
            assert!(ends > now + chrono::Duration::days(2), "{renewed:?}");
        }
    }
    assert_eq!(renewed[1][OTHER], parked, "still parked");
    mail.stop().await;
    mail.prepare().await.unwrap();
    mail.serve().await;
    assert_eq!(by_id(&mail, &ids).await, renewed);
    // One that an own task of the server queued since goes by the last cancelling.
    send(&carol, "new", &[BOB]).await;
    send(&carol, "late", &[LATE]).await;
    let client = way.client(&mail);
    let done = cancel_outside(&client, &table, restored_at, &mut list).await;
    let done = done.unwrap();
    assert_eq!((done.letters, done.parked), (1, 1));
    assert_eq!(renew_inside(&client, &table, now).await.unwrap(), 1, "new");
    assert_eq!(by_id(&mail, &ids).await, renewed);
    assert_eq!(listed.len(), 4);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(letters(&bob).await.is_empty(), "still held");

    // Through: only the fact changes, and nothing is applied or run once more.
    mail.stop().await;
    mail.facts.hold_queue = false;
    let launches = mail.launches.get();
    mail.prepare().await.unwrap();
    assert_eq!(mail.launches.get(), launches);
    mail.serve().await;
    mail.brings(&bob, "Subject: ours").await;
    mail.brings(&bob, "Subject: both").await;
    mail.brings(&bob, "Subject: new").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(waiting(&mail).await.len(), 1, "the parked one");
    assert_eq!(clear_parked(&way.client(&mail)).await.unwrap(), 0);
    assert!(waiting(&mail).await.is_empty());
    assert_eq!(
        relay.load(Ordering::Relaxed),
        came,
        "the cancelled never go"
    );
    assert!(letters(&alice).await.is_empty(), "no notice of any kind");
    assert!(letters(&carol).await.is_empty(), "no notice of any kind");
    mail.stop().await;

    mail.facts.hold_queue = true;
    mail.serve().await;
    let dora = wanted(4, "dora@customer.example", &[], Access::Open);
    settle(&mail, &[dora], &[]).await;
    mail.stop().await;
}
