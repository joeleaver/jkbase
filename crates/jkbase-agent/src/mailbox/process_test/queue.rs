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
const LATE: &str = "Subject: Warning: Delay in message delivery";
/// Many portions, and as many as one writer may have waiting with the others here.
const MANY: usize = 1800;
/// More, by three writers, than one answer has ids: of ten one for Bob, one for him and for outside.
const MIXED: usize = 5400;
/// To as many as a letter may have, with long addresses: more than are read by one call.
const WIDE: usize = 20;
/// Two restores of the same copy, by the host's clock.
const RESTORED: u64 = 1_798_000_000_000_007;
const AGAIN: u64 = RESTORED + 1;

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

/// Each letter in a session of ten, as the settings have it, and twenty sessions at once.
async fn write_many(letters: &[(&Mailbox, String, &[&str])]) {
    for some in letters.chunks(200) {
        let sessions = some.chunks(10).map(|ten| async move {
            for (user, subject, to) in ten {
                write(user, std::slice::from_ref(subject), to).await;
            }
        });
        futures_util::future::join_all(sessions).await;
    }
}

/// The first due first, which the program only does if it is asked to.
async fn waiting_ids(mail: &Mail) -> Vec<Value> {
    let mut ids = Vec::new();
    loop {
        let sort = json!([{"property": "due", "isAscending": true}]);
        let from = json!({"position": ids.len(), "sort": sort});
        let page = mail.manage("x:QueuedMessage/query", from).await["ids"].clone();
        let page = page.as_array().unwrap();
        if page.is_empty() {
            return ids;
        }
        ids.extend(page.iter().cloned());
    }
}

async fn waiting(mail: &Mail) -> Vec<Value> {
    let mut out = Vec::new();
    for ids in waiting_ids(mail).await.chunks(100) {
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

/// When Bob's part is tried again, if it was and he had no room.
fn retried_at(letter: &Value) -> Option<&str> {
    let bob = &letter["recipients"][BOB];
    let failed = bob["status"]["@type"] == "TemporaryFailure";
    bob["retryDue"].as_str().filter(|_| failed)
}

/// Bob's part of these is due then.
async fn bob_is_due(mail: &Mail, letters: &[Value], at: &str) {
    for some in letters.chunks(100) {
        let due = json!({format!("recipients/{BOB}/retryDue"): at});
        let ids = some.iter().map(|l| l["id"].as_str().unwrap().to_string());
        let changes: serde_json::Map<_, _> = ids.map(|id| (id, due.clone())).collect();
        mail.manage("x:QueuedMessage/set", json!({"update": changes}))
            .await;
    }
}

async fn room(mail: &Mail, user: &Mailbox, bytes: u64) {
    let quota = json!({"quotas": {"maxDiskQuota": bytes}});
    let change = json!({"update": {&user.account_id: quota}});
    mail.manage("x:Account/set", change).await;
}

async fn hears_of_a_failure(user: &Mailbox) -> bool {
    letters(user).await.iter().any(|l| l.contains(FAILED))
}

/// The subjects of all that `user` has, sorted: by one command for a folder, as the program takes 2000 in
/// a minute.
async fn subjects(user: &Mailbox) -> Vec<String> {
    let mut c = Line::imap_as(user).await;
    let mut out = Vec::new();
    for folder in [INBOX, JUNK] {
        let said = c.imap(&format!("SELECT {folder}")).await;
        assert!(said.contains("a1 OK"), "{said}");
        let said = c.imap("FETCH 1:* BODY[HEADER.FIELDS (SUBJECT)]").await;
        let lines = said.lines().filter_map(|l| l.split_once("Subject: "));
        out.extend(lines.map(|(_, subject)| subject.trim().to_string()));
    }
    out.sort();
    out
}

async fn arrives(user: &Mailbox, subject: &str) {
    for _ in 0..90 {
        if subjects(user).await.iter().any(|s| s == subject) {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("no {subject}");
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

fn ids_of(letters: &[OutsideLetter]) -> BTreeSet<String> {
    letters.iter().map(|l| l.id.clone()).collect()
}

/// The ids of those that wait for anybody but these of the project's.
fn for_outside(letters: &[Value], ours: &[&str]) -> BTreeSet<String> {
    let is_ours = |address: &str| {
        let name = address.strip_suffix("@customer.example");
        name.is_some_and(|name| ours.contains(&name))
    };
    let waits = |(address, r): (&String, &Value)| {
        let kind = r["status"]["@type"].as_str().unwrap();
        ["Scheduled", "TemporaryFailure"].contains(&kind) && !is_ours(address)
    };
    let outside = letters
        .iter()
        .filter(|l| l["recipients"].as_object().unwrap().iter().any(waits));
    outside
        .map(|l| l["id"].as_str().unwrap().to_string())
        .collect()
}

/// Runs [`cancel_outside`], and gives what it listed, by portion: no letter twice.
async fn cancel(
    mail: &Mail,
    way: &Way,
    all: &AllMailboxes,
) -> (anyhow::Result<(usize, usize)>, Vec<Vec<OutsideLetter>>) {
    cancel_at(mail, way, all, RESTORED).await
}

async fn cancel_at(
    mail: &Mail,
    way: &Way,
    all: &AllMailboxes,
    restored_at: u64,
) -> (anyhow::Result<(usize, usize)>, Vec<Vec<OutsideLetter>>) {
    let mut listed = Vec::new();
    let list = |letters: Arc<Vec<OutsideLetter>>| {
        listed.push(letters.to_vec());
        std::future::ready(Ok(()))
    };
    let done = cancel_outside(&way.client(mail), all, restored_at, list).await;
    let done = done.map(|c| (c.letters, c.parked)).map_err(Into::into);
    let every = listed.concat();
    assert_eq!(ids_of(&every).len(), every.len(), "twice in one run");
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
    let dave = mail.make_mailbox("dave", "customer.example").await;
    let erin = mail.make_mailbox("erin", "customer.example").await;
    write(&carol, &one("mixed"), &[BOB, FRIEND, OTHER]).await;
    write(&carol, &one("ours"), &[BOB]).await;
    write(&carol, &one("half"), &["alice@customer.example", FRIEND]).await;
    write(&carol, &one("nobody"), &[GONE]).await;
    // Both in the VM's one queue for the project's domain.
    write(&carol, &one("hidden"), &[BOB, GONE]).await;
    mail.brings(&alice, "Subject: half").await;
    // Late, and its writer has been told so, once and for all: no next notice.
    write(&alice, &one("late"), &[BOB, FRIEND]).await;
    let mut late = waits_for(&mail, &[BOB, FRIEND]).await;
    let due = "2026-01-01T00:00:00Z";
    let notify = |who: &str| format!("recipients/{who}/notifyDue");
    let told = json!({notify(BOB): due, notify(FRIEND): due, "nextRetry": due});
    change(&mail, &late, told).await;
    mail.brings(&alice, LATE).await;
    let is_told = |l: &Value| {
        let next = [BOB, FRIEND].map(|who| l["recipients"][who]["notifyDue"].as_str());
        next.iter().all(|at| at.unwrap() < "1971")
    };
    for _ in 0..40 {
        late = waits_for(&mail, &[BOB, FRIEND]).await;
        if is_told(&late) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    println!("past its last notice: {}", late["recipients"]);
    assert!(is_told(&late), "{late}");
    let wide: Vec<String> = (10..60)
        .map(|n| format!("{}{n}@{}.example", "w".repeat(60), "e".repeat(60)))
        .collect();
    let wide: Vec<&str> = wide.iter().map(String::as_str).collect();
    let wide = (0..WIDE).map(|n| (&alice, format!("wide {n}"), &wide[..]));
    write_many(&wide.collect::<Vec<_>>()).await;
    let out = (0..MANY).map(|n| (&carol, format!("out {n}"), &[FRIEND][..]));
    write_many(&out.collect::<Vec<_>>()).await;
    mail.manage("x:Account/set", json!({"destroy": [gone.account_id]}))
        .await;
    let copied = waiting(&mail).await.len();
    assert_eq!(copied, MANY + WIDE + 6);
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
    let mixed = waits_for(&mail, &[BOB, FRIEND, OTHER]).await;
    change(&mail, &mixed, json!({"nextRetry": due})).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((relay.came(), waiting(&mail).await.len()), (0, copied));

    let ours = ["alice", "bob", "carol", "dave", "erin"];
    let table = [
        wanted(1, "alice@customer.example", &[], Access::Open),
        wanted(2, BOB, &[], Access::Suspended),
        wanted(3, "carol@customer.example", &[], Access::Open),
        wanted(4, "dave@customer.example", &[], Access::Open),
        wanted(5, "erin@customer.example", &[], Access::Open),
    ];
    let all = AllMailboxes::of_rows(table.into_iter().map(anyhow::Ok)).unwrap();
    let outside = for_outside(&waiting(&mail).await, &ours);
    let bobs_own = waits_for(&mail, &[BOB]).await["id"].clone();
    let bobs_own = bobs_own.as_str().unwrap();
    assert!(!outside.contains(bobs_own) && outside.len() == copied - 1);
    let due_first = waiting_ids(&mail).await.into_iter().take(QUEUE_PORTION);
    let mut due_first: BTreeSet<_> = due_first
        .map(|id| id.as_str().unwrap().to_string())
        .collect();
    let mut listed: Vec<OutsideLetter> = Vec::new();
    // Killed between a list and what is cancelled of it, which is the 12th call: nothing is gone, and
    // the same portion is listed again.
    let (done, first) = cancel(&mail, &Way::cut(12, Cut::Unsent), &all).await;
    assert!(done.is_err() && first.len() == 1);
    // Of the first hundred due, all but the letter for Bob alone.
    assert!(due_first.remove(bobs_own), "{bobs_own} in {due_first:?}");
    assert_eq!(ids_of(&first[0]), due_first);
    assert_eq!(first[0].len(), QUEUE_PORTION - 1);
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
        assert!(ids_of(&listed).len() >= copied - waiting(&mail).await.len());
    }
    let began = std::time::Instant::now();
    let (done, more) = cancel(&mail, &Way::whole(), &all).await;
    println!("{done:?} in {} portions, {:?}", more.len(), began.elapsed());
    assert!(more.len() > 5 && more.iter().all(|p| p.len() <= QUEUE_PORTION));
    let more: Vec<_> = more.into_iter().flatten().collect();
    assert_eq!(done.unwrap(), (more.len(), 3));
    listed.extend(more);
    // Each that was for outside, and nothing else: only what a kill came between is listed again.
    assert_eq!(ids_of(&listed), outside);
    assert_eq!(outside.len(), MANY + WIDE + 5);
    let own = waits_for(&mail, &[BOB]).await;
    assert_eq!(own["id"], bobs_own);
    assert_eq!(
        own["recipients"][BOB]["status"]["@type"],
        "TemporaryFailure"
    );
    let mixed = listed.iter().find(|l| l.to.len() == 2).unwrap();
    assert_eq!(mixed.to, [FRIEND, OTHER]);
    assert_eq!(mixed.from, carol.address);
    assert!(mixed.queued_at.is_some() && mixed.stays);
    assert_eq!(waiting(&mail).await.len(), 4);
    let (again, more) = cancel(&mail, &Way::whole(), &all).await;
    assert_eq!((again.unwrap(), more.len()), ((0, 3), 0));

    // A second restore, of a copy with those parked: they are in its list too, and once.
    for parked in [3, 0] {
        let (done, more) = cancel_at(&mail, &Way::whole(), &all, AGAIN).await;
        assert_eq!(done.unwrap(), (parked, 3));
        assert_eq!(more.into_iter().flatten().count(), parked);
    }

    let parked = for_outside(&waiting(&mail).await, &ours);
    assert_eq!(parked.len(), 3);

    // More than one answer tells, of all kinds.
    let bulk = (0..MIXED).map(|n| {
        let writer = [&carol, &dave, &erin][n % 3];
        let to: &[&str] = [&[BOB][..], &[BOB, FRIEND], &[FRIEND]][(n / 3 % 10).min(2)];
        (writer, format!("bulk {n}"), to)
    });
    write_many(&bulk.collect::<Vec<_>>()).await;
    assert_eq!(waiting_ids(&mail).await.len(), MIXED + 4);
    let mut outside = for_outside(&waiting(&mail).await, &ours);
    outside.retain(|id| !parked.contains(id));
    let began = std::time::Instant::now();
    let way = Way::whole();
    let (done, more) = cancel_at(&mail, &way, &all, AGAIN).await;
    let each = began.elapsed() / way.calls() as u32;
    let (portions, calls) = (more.len(), way.calls());
    println!("{done:?} in {portions} portions, {calls} calls of {each:?}");
    // The hour that a run may take is reckoned with it.
    assert!(each < Duration::from_millis(40), "{each:?}");
    assert_eq!(done.unwrap(), (MIXED / 10 * 9, MIXED / 10 + 3));
    assert_eq!(ids_of(&more.concat()), outside);
    let ours = waiting(&mail).await;
    assert_eq!(ours.len(), MIXED / 5 + 4);
    let bobs = ours.iter().filter(|l| {
        let bob = &l["recipients"][BOB]["status"]["@type"];
        bob == "Scheduled" || bob == "TemporaryFailure"
    });
    assert_eq!(bobs.count(), ours.len(), "none of ours is cancelled");
    // Not before the others.
    let hidden = waits_for(&mail, &[BOB, GONE]).await;
    let later = "2150-01-01T00:00:00Z";
    let end = json!({"@type": "Ttl", "expiresAt": later});
    let at = |what: &str| format!("recipients/{BOB}/{what}");
    let put_off = json!({at("retryDue"): later, at("notifyDue"): later, at("expires"): end});
    change(&mail, &hidden, put_off).await;
    first_boot::stop(&mut held).await.unwrap();

    // Opened: what is ours arrives, once there is room, and nothing else happens.
    mail.serve().await;
    let way = Way::whole();
    let client = way.client(&mail);
    assert!(clear_parked(&client).await.unwrap() > 0);
    let hidden = hidden["id"].clone();
    // Each was tried for him: one that is on its way must not be changed.
    let mut others = Vec::new();
    for _ in 0..240 {
        others = waiting(&mail).await;
        others.retain(|l| l["id"] != hidden);
        if others.iter().all(|l| retried_at(l) > Some(due)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(others.iter().all(|l| retried_at(l) > Some(due)));
    room(&mail, &bob, 100 << 20).await;
    bob_is_due(&mail, &others, due).await;
    arrives(&bob, "mixed").await;
    arrives(&bob, "ours").await;
    let mut left = waiting_ids(&mail).await;
    for _ in 0..240 {
        assert!(clear_parked(&client).await.unwrap() > 0, "one is hidden");
        left = waiting_ids(&mail).await;
        if left.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Nobody parked has a date of their own any more, and it still isn't said that none is left.
    assert_eq!(left, [hidden]);
    assert_eq!(clear_parked(&client).await.unwrap(), 1);
    bob_is_due(&mail, &waiting(&mail).await, due).await;
    arrives(&bob, "hidden").await;
    let mut parked = 1;
    for _ in 0..40 {
        parked = clear_parked(&client).await.unwrap();
        if parked == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!((parked, waiting(&mail).await.len()), (0, 0));
    for (n, writer) in [&carol, &dave, &erin].into_iter().enumerate() {
        assert!(!hears_of_a_failure(writer).await, "{n}");
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(relay.came(), 0);
    assert!(!hears_of_a_failure(&carol).await);
    let bulk = (0..MIXED).filter(|n| n / 3 % 10 < 2);
    let mut his: Vec<_> = bulk.map(|n| format!("bulk {n}")).collect();
    his.extend(["mixed", "ours", "late", "hidden"].map(str::to_string));
    his.sort();
    assert!(subjects(&bob).await == his, "each of ours arrived, once");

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
