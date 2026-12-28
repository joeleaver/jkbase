//! What waits in the queue of a disk that was put back from its copy (design §7): how the real
//! program takes recipients out of a letter, and that the host's way of doing it tells nobody of a
//! failure and sends nothing.

use super::harness::*;
use super::management::{Cut, Way, wanted};
use crate::mailbox::{Run, first_boot, manifest};
use jkbase_common::mailbox::*;
use jkbase_mail_admin::{
    Access, AllMailboxes, OutsideLetter, QUEUE_PORTION, cancel_outside, clear_parked,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;

const FRIEND: &str = "friend@elsewhere.example";
const OTHER: &str = "o/ther~1@elsewhere.example";
const BOB: &str = "bob@customer.example";
const GONE: &str = "gone@customer.example";
/// As the notice says it.
const FAILED: &str = "could not be delivered";
/// Many portions, and more than the host looks at in an ordinary round.
const MANY: usize = 3000;

/// The host's relay: counts who comes, and hangs up.
struct Relay(Arc<AtomicUsize>, tokio::task::JoinHandle<()>);

impl Relay {
    async fn open() -> Self {
        let came = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind((HOST, 587)).await.unwrap();
        let count = came.clone();
        let task = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        Self(came, task)
    }

    fn came(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.1.abort();
    }
}

async fn write(user: &Mailbox, subjects: &[String], to: &[&str]) {
    let mut c = Line::submission_as(user).await;
    for subject in subjects {
        let mut commands = vec![format!("MAIL FROM:<{}>", user.address)];
        commands.extend(to.iter().map(|to| format!("RCPT TO:<{to}>")));
        for command in commands {
            let said = c.smtp(&command).await;
            assert!(said.starts_with("250"), "{command}: {said}");
        }
        assert!(c.smtp("DATA").await.starts_with("354"));
        let letter = format!(
            "From: {}\r\nSubject: {subject}\r\n\r\nHello\r\n.",
            user.address
        );
        let said = c.smtp(&letter).await;
        assert!(said.starts_with("250"), "{subject}: {said}");
    }
}

async fn waiting(mail: &Mail) -> Vec<Value> {
    let ids = mail.manage("x:QueuedMessage/query", json!({})).await["ids"].clone();
    let mut out = Vec::new();
    for ids in ids.as_array().unwrap().chunks(100) {
        let some = mail
            .manage("x:QueuedMessage/get", json!({"ids": ids}))
            .await;
        out.extend(some["list"].as_array().unwrap().iter().cloned());
    }
    out
}

/// The one waiting letter for just these.
async fn waits_for(mail: &Mail, to: &[&str]) -> Value {
    let to: BTreeSet<&str> = to.iter().copied().collect();
    let all = waiting(mail).await;
    let is = |l: &&Value| {
        let has = l["recipients"].as_object().unwrap().keys();
        has.map(String::as_str).collect::<BTreeSet<_>>() == to
    };
    all.iter()
        .find(is)
        .unwrap_or_else(|| panic!("{to:?} in {all:?}"))
        .clone()
}

async fn change(mail: &Mail, letter: &Value, patch: Value) {
    let id = letter["id"].as_str().unwrap();
    mail.manage("x:QueuedMessage/set", json!({"update": {id: patch}}))
        .await;
}

async fn room(mail: &Mail, user: &Mailbox, bytes: u64) {
    let quota = json!({"quotas": {"maxDiskQuota": bytes}});
    let change = json!({"update": {&user.account_id: quota}});
    mail.manage("x:Account/set", change).await;
}

async fn hears_of_a_failure(user: &Mailbox) -> bool {
    letters(user).await.iter().any(|l| l.contains(FAILED))
}

/// The settings with a role that sends nothing, for [`serve_held`].
fn with_a_role(mail: &Mail) {
    let path = mail.paths.layer_seen.join("settings.json");
    let settings = std::fs::read_to_string(&path).unwrap();
    let mut settings: Value = serde_json::from_str(&settings).unwrap();
    let step = json!({"why": "a test", "only": "x:ClusterRole", "key": "name", "objects": [{
        "name": "queue-held", "listeners": {"@type": "EnableAll"},
        "tasks": {"@type": "DisableSome", "taskTypes": {"outboundMta": true}}}]});
    settings["steps"].as_array_mut().unwrap().push(step);
    std::fs::write(&path, settings.to_string()).unwrap();
}

/// Serving, with nothing leaving the queue: neither out nor into a mailbox.
async fn serve_held(mail: &Mail) -> tokio::process::Child {
    let mut m = manifest(&Run::Serve, &mail.facts, &mail.paths);
    m.env.insert("STALWART_ROLE".into(), "queue-held".into());
    let child = mail.launch(&m).unwrap();
    for _ in 0..400 {
        if connect(HOST, HTTP_PORT).await.is_ok() {
            return child;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not listening\n{}", mail.log());
}

/// Runs [`cancel_outside`], and gives what it listed, by portion.
async fn cancel(
    mail: &Mail,
    way: &Way,
    all: &AllMailboxes,
) -> (anyhow::Result<(usize, usize)>, Vec<Vec<OutsideLetter>>) {
    let mut listed = Vec::new();
    let list = |letters: Arc<Vec<OutsideLetter>>| {
        listed.push(letters.to_vec());
        std::future::ready(Ok(()))
    };
    let done = cancel_outside(&way.client(mail), all, list).await;
    let done = done.map(|c| (c.letters, c.parked)).map_err(Into::into);
    (done, listed)
}

pub async fn a_restored_queue_is_cancelled_in_silence() {
    let mut mail = Mail::new();
    with_a_role(&mail);
    mail.prepare().await.unwrap();
    mail.serve().await;
    let alice = mail.make_mailbox("alice", "customer.example").await;
    let bob = mail.make_mailbox("bob", "customer.example").await;
    let gone = mail.make_mailbox("gone", "customer.example").await;
    // Without room a letter waits.
    room(&mail, &bob, 1).await;
    room(&mail, &gone, 1).await;
    let one = |s: &str| [s.to_string()];

    // The wire, and why nobody is just taken out of a letter that stays: its writer is told.
    write(&alice, &one("raw"), &[BOB, FRIEND]).await;
    let raw = waits_for(&mail, &[BOB, FRIEND]).await;
    change(&mail, &raw, json!({format!("recipients/{FRIEND}"): null})).await;
    let raw = waits_for(&mail, &[BOB, FRIEND]).await;
    let status = &raw["recipients"][FRIEND]["status"]["@type"];
    assert_eq!(status, "PermanentFailure", "{raw}");
    change(&mail, &raw, json!({"nextRetry": "2026-01-01T00:00:00Z"})).await;
    mail.brings(&alice, FAILED).await;
    let raw = waits_for(&mail, &[BOB, FRIEND]).await;
    change(&mail, &raw, json!({format!("recipients/{BOB}"): null})).await;
    assert!(waiting(&mail).await.is_empty(), "with the last one it goes");

    // The queue of the copy. Carol writes, who has no notice yet.
    let carol = mail.make_mailbox("carol", "customer.example").await;
    write(&carol, &one("mixed"), &[BOB, FRIEND, OTHER]).await;
    write(&carol, &one("ours"), &[BOB]).await;
    write(&carol, &one("half"), &["alice@customer.example", FRIEND]).await;
    write(&carol, &one("nobody"), &[GONE]).await;
    mail.brings(&alice, "Subject: half").await;
    let subjects: Vec<String> = (0..MANY).map(|n| format!("out {n}")).collect();
    // Ten to a session, as the settings have it.
    for some in subjects.chunks(200) {
        let sessions = some.chunks(10).map(|ten| write(&carol, ten, &[FRIEND]));
        futures_util::future::join_all(sessions).await;
    }
    mail.manage("x:Account/set", json!({"destroy": [gone.account_id]}))
        .await;
    let copied = waiting(&mail).await.len();
    assert_eq!(copied, MANY + 4);
    // As old as a restored one is: past its end.
    let expired = json!({"@type": "Ttl", "expiresAt": "2026-01-01T00:00:00Z"});
    let old = waits_for(&mail, &[GONE]).await;
    mail.stop().await;

    // Started with sending held back, nothing leaves and nobody is told. Without that, a letter goes to
    // the relay within two seconds, before the host could have asked: shown at the end.
    let relay = Relay::open().await;
    let mut held = serve_held(&mail).await;
    change(
        &mail,
        &old,
        json!({format!("recipients/{GONE}/expires"): expired}),
    )
    .await;
    let due = waits_for(&mail, &[BOB, FRIEND, OTHER]).await;
    change(&mail, &due, json!({"nextRetry": "2026-01-01T00:00:00Z"})).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((relay.came(), waiting(&mail).await.len()), (0, copied));

    let table = [
        wanted(1, "alice@customer.example", &[], Access::Open),
        wanted(2, BOB, &[], Access::Suspended),
        wanted(3, "carol@customer.example", &[], Access::Open),
    ];
    let all = AllMailboxes::of_rows(table.into_iter().map(anyhow::Ok)).unwrap();
    let mut listed: Vec<OutsideLetter> = Vec::new();
    // Killed between a list and what is cancelled of it, which is the 12th call: nothing is gone, and
    // the same portion is listed again.
    let (done, first) = cancel(&mail, &Way::cut(12, Cut::Unsent), &all).await;
    assert!(done.is_err() && first.len() == 1 && first[0].len() == QUEUE_PORTION);
    assert_eq!(waiting(&mail).await.len(), copied);
    // In the middle of it, with ten letters gone; then while it reads, and some portions on.
    for (at, how) in [
        (12, Cut::Unheard),
        (5, Cut::Unsent),
        (15, Cut::Unheard),
        (100, Cut::Unsent),
        (100, Cut::Unheard),
    ] {
        let (done, more) = cancel(&mail, &Way::cut(at, how), &all).await;
        assert!(done.is_err(), "{at} {how:?}");
        if at == 12 {
            assert_eq!(more, first);
        }
        listed.extend(more.into_iter().flatten());
        // Whatever is gone was listed.
        let ids: BTreeSet<&str> = listed.iter().map(|l| &*l.id).collect();
        assert!(ids.len() >= copied - waiting(&mail).await.len());
    }
    let began = std::time::Instant::now();
    let (done, more) = cancel(&mail, &Way::whole(), &all).await;
    println!("{done:?} in {} portions, {:?}", more.len(), began.elapsed());
    assert!(more.len() > 10 && more.iter().all(|p| p.len() <= QUEUE_PORTION));
    let more: Vec<_> = more.into_iter().flatten().collect();
    assert_eq!(done.unwrap(), (more.len(), 1));
    listed.extend(more);
    let ids: BTreeSet<&str> = listed.iter().map(|l| &*l.id).collect();
    assert_eq!(ids.len(), MANY + 3, "all but the one for Bob alone");
    let mixed = listed.iter().find(|l| l.to.len() == 2).unwrap();
    assert_eq!(mixed.to, [FRIEND, OTHER]);
    assert_eq!(mixed.from, carol.address);
    assert!(mixed.queued_at.is_some() && mixed.stays);
    assert_eq!(waiting(&mail).await.len(), 2);
    let (again, more) = cancel(&mail, &Way::whole(), &all).await;
    assert_eq!((again.unwrap(), more.len()), ((0, 1), 0));
    first_boot::stop(&mut held).await.unwrap();

    // Opened: what is ours arrives, once there is room, and nothing else happens.
    mail.serve().await;
    let way = Way::whole();
    let client = way.client(&mail);
    assert_eq!(clear_parked(&client).await.unwrap(), 1);
    room(&mail, &bob, 10 << 20).await;
    for letter in waiting(&mail).await {
        let now = json!({format!("recipients/{BOB}/retryDue"): "2026-01-01T00:00:00Z"});
        change(&mail, &letter, now).await;
    }
    mail.brings(&bob, "Subject: mixed").await;
    mail.brings(&bob, "Subject: ours").await;
    let mut left = 1;
    for _ in 0..40 {
        left = clear_parked(&client).await.unwrap();
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!((left, waiting(&mail).await.len()), (0, 0));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(relay.came(), 0);
    assert!(!hears_of_a_failure(&carol).await);

    // The other way round: an ordinary start lets out what is due, and tells of what is past its end.
    mail.stop().await;
    let mut held = serve_held(&mail).await;
    write(&carol, &one("due"), &[FRIEND]).await;
    write(&carol, &one("past"), &[OTHER]).await;
    let past = waits_for(&mail, &[OTHER]).await;
    let expired = json!({"@type": "Ttl", "expiresAt": "2026-01-01T00:00:00Z"});
    let end = json!({format!("recipients/{}/expires", OTHER.replace('~', "~0").replace('/', "~1")): expired});
    change(&mail, &past, end).await;
    first_boot::stop(&mut held).await.unwrap();
    assert_eq!(relay.came(), 0);
    mail.serve().await;
    mail.brings(&carol, FAILED).await;
    assert!(relay.came() > 0);
    mail.stop().await;
}
