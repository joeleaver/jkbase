use super::super::Taken;
use super::super::body::LOST_AFTER;
use super::super::script::{Meets, Script, open, spool, taken};
use super::super::slots::PER_VM;
use super::super::spool::mailbox_key;
use super::super::store::Fault;
use super::*;
use crate::inbound::schedule::{SERVER_REST, rest_for};
use jkbase_common::mail_inbound::{DeliverResponse, MailboxTarget};

const DAY: u64 = 86_400;

fn no() -> DeliverResponse {
    DeliverResponse::retry("r")
}

fn dispatcher(s: &Arc<MailboxSpool>, p: &Arc<Script>) -> MailboxDispatcher {
    MailboxDispatcher::new(s.clone(), p.clone())
}

/// Forty days old, so past every limit an app's copy has.
#[tokio::test]
async fn only_three_answers_drop_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let r = || "r".to_string();
    let cases = [
        ("delivered", Meets::Says(DeliverResponse::Delivered), None),
        ("deleted", Meets::Says(DeliverResponse::Deleted), None),
        ("purged", Meets::Says(DeliverResponse::Purged), None),
        ("retry", Meets::Says(no()), Some(3600)),
        (
            "hold",
            Meets::Says(DeliverResponse::Hold { reason: r() }),
            Some(3600),
        ),
        (
            "failed",
            Meets::Says(DeliverResponse::Failed { reason: r() }),
            Some(3600),
        ),
        (
            "aside",
            Meets::Says(DeliverResponse::SetAside),
            Some(SELDOM),
        ),
        ("409", Meets::Status(409), Some(3600)),
        ("400", Meets::Status(400), Some(3600)),
        (
            "soon",
            Meets::Says(DeliverResponse::Retry {
                reason: r(),
                soon: true,
            }),
            Some(60),
        ),
        ("422", Meets::Status(422), Some(3600)),
        ("none", Meets::NoAnswer, Some(300)),
    ];
    for (i, (name, meets, wait)) in cases.into_iter().enumerate() {
        let (id, t) = (format!("in_{i:02x}"), taken(name, name));
        p.meets(name, meets);
        spool(
            &s,
            &id,
            std::slice::from_ref(&t),
            b"m".to_vec(),
            now_unix() - 40 * DAY,
        )
        .await
        .unwrap();
        for _ in 0..9 {
            // Due at once, however long it was put off.
            s.keep_copy(&id, &mailbox_key(&t.mailbox), 0, None)
                .await
                .unwrap();
        }
        let before = p.offered().len();
        // One of its own for each: a rest or a closed gate is the last one's.
        dispatcher(&s, &p).settle().await;
        assert_eq!(p.offered().len(), before + 1, "{name}: tried once");
        let left = s.get(&id).await.unwrap();
        assert_eq!(left.is_some(), wait.is_some(), "{name}");
        assert_eq!(s.read_body(&id).await.is_ok(), wait.is_some(), "{name}");
        if let (Some(e), Some(wait)) = (left, wait) {
            let ahead = e.copies[0].next_attempt_unix - now_unix();
            assert!(wait - 5 <= ahead && ahead <= wait, "{name}: {ahead}");
            assert_eq!(e.copies[0].set_aside, name == "aside");
            let tries = match name {
                "aside" => 0,
                "soon" => 9,
                _ => 10,
            };
            assert_eq!(e.copies[0].attempts, tries, "{name}");
        }
    }
    let first = &p.offered.lock().unwrap()[0];
    assert_eq!(first.1, b"m");
    let want = MailboxTarget {
        mbx_id: "mbx-delivered".into(),
        mailbox_id: "delivered".into(),
    };
    assert_eq!(first.0.mailbox, Some(want));
}

/// A report that is refused or unanswered keeps the message, and nothing is offered before it.
#[tokio::test(start_paused = true)]
async fn nothing_is_offered_before_its_report_and_no_refusal_drops_it() {
    for refusal in [PolicyError::Final(409), PolicyError::Retryable("x".into())] {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path()).await;
        let p = Arc::new(Script::default());
        *p.accepted.lock().unwrap() = Some(refusal);
        spool(&s, "in_01", &[taken("p", "a")], vec![1], now_unix())
            .await
            .unwrap();
        let d = dispatcher(&s, &p);
        d.settle().await;
        assert_eq!(p.reported.lock().unwrap().len(), 1);
        assert!(p.offered().is_empty());
        assert!(!s.get("in_01").await.unwrap().unwrap().reported);
        *p.accepted.lock().unwrap() = None;
        tokio::time::advance(REPORT_RETRY).await;
        d.settle().await;
        assert_eq!(p.offered(), ["a"]);
        assert!(s.all().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_restart_goes_on_from_every_state() {
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(Script::default());
    let to = [taken("p", "a"), taken("p", "b")];
    let b = mailbox_key(&to[1].mailbox);
    {
        let s = open(dir.path()).await;
        for id in ["in_01", "in_02", "in_03", "in_04"] {
            spool(&s, id, &to, vec![1], now_unix()).await.unwrap();
        }
        // 1: neither reported nor tried. 2: reported. 3: one of two delivered. 4: set aside, due.
        for id in ["in_02", "in_03", "in_04"] {
            s.mark_reported(id).await.unwrap();
        }
        s.finish_copy("in_03", &b).await.unwrap();
        s.keep_copy("in_04", &b, 0, Some(true)).await.unwrap();
    }
    let s = open(dir.path()).await;
    dispatcher(&s, &p).settle().await;
    let mut got: Vec<_> = p
        .offered
        .lock()
        .unwrap()
        .iter()
        .map(|(m, ..)| (m.in_id.clone(), m.mailbox.clone().unwrap().mailbox_id))
        .collect();
    got.sort();
    let want = [
        ("in_01", "a"),
        ("in_01", "b"),
        ("in_02", "a"),
        ("in_02", "b"),
        ("in_03", "a"),
        ("in_04", "a"),
        ("in_04", "b"),
    ];
    assert_eq!(got, want.map(|(i, m)| (i.to_string(), m.to_string())));
    let reported: Vec<_> = p
        .reported
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.in_id.clone())
        .collect();
    assert_eq!(reported, ["in_01"]);
    assert!(s.all().await.unwrap().is_empty());
}

/// Spool one message for `to`, whose body then goes.
async fn without_body(dir: &std::path::Path, to: &[Taken]) -> Arc<MailboxSpool> {
    let s = open(dir).await;
    spool(&s, "in_01", to, b"m".to_vec(), now_unix())
        .await
        .unwrap();
    std::fs::remove_file(dir.join("bodies/in_01")).unwrap();
    s
}

/// The first copy of `in_01`, made due now, and its body missed `ago` seconds earlier than it was.
async fn later(s: &MailboxSpool, ago: u64) {
    let e = s.get("in_01").await.unwrap().unwrap();
    if let Some(since) = e.body_missing_since {
        s.body_missing("in_01", Some(since - ago)).await.unwrap();
    }
    for c in &e.copies {
        s.keep_copy("in_01", &mailbox_key(&c.mailbox), 0, None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_message_is_lost_once_it_is_missing_for_an_hour() {
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(Script::default());
    p.meets("a", Meets::Says(DeliverResponse::Lost));
    let to = [taken("p", "a"), taken("p", "b")];
    let mut s = without_body(dir.path(), &to).await;
    spool(&s, "in_02", &[taken("p", "c")], vec![2], now_unix())
        .await
        .unwrap();
    for ago in [0, LOST_AFTER - 10] {
        later(&s, ago).await;
        dispatcher(&s, &p).settle().await;
        assert_eq!(p.offered(), ["c"], "the other mail goes");
        let e = s.get("in_01").await.unwrap().unwrap();
        let since = e.body_missing_since.unwrap();
        for c in &e.copies {
            assert_eq!(c.next_attempt_unix, since + LOST_AFTER);
        }
        // Remembered.
        drop(s);
        s = open(dir.path()).await;
    }
    assert_eq!(p.reported.lock().unwrap().len(), 2, "reported all the same");
    later(&s, 10).await;
    dispatcher(&s, &p).settle().await;
    let offered = p.offered.lock().unwrap()[1..].to_vec();
    assert_eq!(offered.len(), 2);
    for (meta, body, _) in &offered {
        assert!(meta.body_lost && body.is_empty());
        let sha = jkbase_common::mail_inbound::sha256_hex(b"m");
        assert_eq!(meta.body_sha256, sha);
    }
    assert!(s.all().await.unwrap().is_empty());
}

/// Its report, once it goes, comes before the word that it's lost.
#[tokio::test(start_paused = true)]
async fn a_lost_message_is_reported_first() {
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(Script::default());
    let s = without_body(dir.path(), &[taken("p", "a")]).await;
    s.body_missing("in_01", Some(5)).await.unwrap();
    *p.accepted.lock().unwrap() = Some(PolicyError::Final(409));
    let d = dispatcher(&s, &p);
    d.settle().await;
    assert!(p.offered().is_empty() && p.reported.lock().unwrap().len() == 1);
    *p.accepted.lock().unwrap() = None;
    tokio::time::advance(REPORT_RETRY).await;
    d.settle().await;
    assert!(p.offered.lock().unwrap()[0].0.body_lost);
}

#[tokio::test]
async fn only_four_answers_drop_a_lost_copy() {
    let r = || "r".to_string();
    let cases = [
        (Meets::Says(DeliverResponse::Delivered), None),
        (Meets::Says(DeliverResponse::Deleted), None),
        (Meets::Says(DeliverResponse::Purged), None),
        (Meets::Says(DeliverResponse::Lost), None),
        (Meets::Says(no()), Some(SELDOM)),
        (Meets::Says(DeliverResponse::SetAside), Some(SELDOM)),
        (
            Meets::Says(DeliverResponse::Hold { reason: r() }),
            Some(SELDOM),
        ),
        (
            Meets::Says(DeliverResponse::Failed { reason: r() }),
            Some(SELDOM),
        ),
        // An older server, which doesn't know the word.
        (Meets::Status(400), Some(SELDOM)),
        (Meets::Status(409), Some(SELDOM)),
        (Meets::NoAnswer, Some(120)),
    ];
    for (i, (meets, wait)) in cases.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let p = Arc::new(Script::default());
        p.meets("a", meets);
        let s = without_body(dir.path(), &[taken("p", "a")]).await;
        s.body_missing("in_01", Some(5)).await.unwrap();
        later(&s, 0).await;
        dispatcher(&s, &p).settle().await;
        assert!(p.offered.lock().unwrap()[0].0.body_lost, "{i}");
        let left = s.get("in_01").await.unwrap();
        let ahead = left.map(|e| e.copies[0].next_attempt_unix - now_unix());
        match (ahead, wait) {
            (None, None) => {}
            (Some(a), Some(w)) => assert!(w - 5 <= a && a <= w, "{i}: {a}"),
            other => panic!("{i}: {other:?}"),
        }
    }
}

/// The message is here, so the server's word that it's lost is a mistake.
#[tokio::test]
async fn lost_ends_no_copy_that_was_offered_whole() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    p.meets("a", Meets::Says(DeliverResponse::Lost));
    spool(&s, "in_01", &[taken("p", "a")], vec![1], 5)
        .await
        .unwrap();
    dispatcher(&s, &p).settle().await;
    assert_eq!(p.offered(), ["a"]);
    assert!(s.get("in_01").await.unwrap().is_some());
    assert!(s.read_body("in_01").await.is_ok());
}

/// Back after a while, even after it was offered as lost: it goes whole, and if it is missing again
/// the hour begins anew.
#[tokio::test]
async fn a_message_that_comes_back_is_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(Script::default());
    p.meets("a", Meets::Says(no()));
    let s = without_body(dir.path(), &[taken("p", "a")]).await;
    let file = dir.path().join("bodies/in_01");
    dispatcher(&s, &p).settle().await;
    later(&s, LOST_AFTER).await;
    dispatcher(&s, &p).settle().await;
    std::fs::write(&file, b"m").unwrap();
    later(&s, 0).await;
    dispatcher(&s, &p).settle().await;
    let seen = |i: usize| {
        let o = p.offered.lock().unwrap();
        (o.len(), o[i].0.body_lost, o[i].1.clone())
    };
    assert_eq!(seen(0), (2, true, vec![]));
    assert_eq!(seen(1), (2, false, b"m".to_vec()));
    std::fs::remove_file(&file).unwrap();
    later(&s, LOST_AFTER).await;
    dispatcher(&s, &p).settle().await;
    assert_eq!(p.offered().len(), 2, "missing since just now");
}

/// What isn't a file that is gone from a spool that is there says nothing of the message.
#[tokio::test]
async fn trouble_with_the_disk_loses_nothing() {
    type Break = fn(&std::path::Path);
    let cases: [(&str, Break); 4] = [
        ("no directory", |d| {
            std::fs::remove_dir(d.join("bodies")).unwrap()
        }),
        ("no spool", |d| {
            std::fs::rename(d.join("mailbox.redb"), d.join("elsewhere")).unwrap()
        }),
        ("cut short", |d| {
            std::fs::write(d.join("bodies/in_01"), b"").unwrap()
        }),
        ("too long", |d| {
            std::fs::write(d.join("bodies/in_01"), b"mm").unwrap()
        }),
    ];
    for (what, broken) in cases {
        let dir = tempfile::tempdir().unwrap();
        let p = Arc::new(Script::default());
        let s = without_body(dir.path(), &[taken("p", "a")]).await;
        broken(dir.path());
        dispatcher(&s, &p).settle().await;
        let e = s.get("in_01").await.unwrap().unwrap();
        assert_eq!(e.body_missing_since, None, "{what}");
        assert!(e.copies[0].next_attempt_unix > now_unix(), "{what}");
        // Nor once it was missed long ago.
        s.body_missing("in_01", Some(5)).await.unwrap();
        later(&s, 0).await;
        dispatcher(&s, &p).settle().await;
        assert!(p.offered().is_empty(), "{what}");
    }
}

/// A clock that was ahead when the body was missed doesn't put its end off.
#[tokio::test]
async fn a_body_missed_in_the_future_is_missed_now() {
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(Script::default());
    let s = without_body(dir.path(), &[taken("p", "a")]).await;
    let far = now_unix() + 365 * DAY;
    s.body_missing("in_01", Some(far)).await.unwrap();
    dispatcher(&s, &p).settle().await;
    let e = s.get("in_01").await.unwrap().unwrap();
    assert!(e.body_missing_since.unwrap() <= now_unix());
    assert!(p.offered().is_empty());
}

struct Running {
    _dir: tempfile::TempDir,
    s: Arc<MailboxSpool>,
    p: Arc<Script>,
    n: std::cell::Cell<u32>,
    stop: watch::Sender<bool>,
    run: tokio::task::JoinHandle<()>,
}

const HANG: Duration = Duration::from_secs(80);

/// A dispatcher at work.
async fn running() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let (stop, rx) = watch::channel(false);
    let run = tokio::spawn(dispatcher(&s, &p).run(rx));
    Running {
        _dir: dir,
        s,
        p,
        n: Default::default(),
        stop,
        run,
    }
}

impl Running {
    async fn letter(&self, to: &Taken) {
        self.n.set(self.n.get() + 1);
        let id = format!("in_{:04x}", self.n.get());
        spool(&self.s, &id, std::slice::from_ref(to), vec![1], now_unix())
            .await
            .unwrap();
    }

    async fn hangs(&self, to: &Taken, letters: usize) {
        self.p.meets(&to.mailbox.mailbox_id, Meets::Hangs(HANG));
        for _ in 0..letters {
            self.letter(to).await;
        }
    }

    fn tries(&self, mailbox: &str) -> usize {
        self.p.offered().iter().filter(|m| *m == mailbox).count()
    }

    /// A letter to `to` goes at once.
    async fn goes(&self, to: &Taken) {
        let (m, t0) = (&to.mailbox.mailbox_id, Instant::now());
        let before = self.tries(m);
        self.letter(to).await;
        while self.tries(m) == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(t0.elapsed() < Duration::from_secs(1), "{m} waits");
        }
    }

    async fn end(self) {
        self.stop.send(true).unwrap();
        self.run.await.unwrap();
    }
}

/// As many tenants' mail servers hang as leave one first slot, each with all the slots it can get.
#[tokio::test(start_paused = true)]
async fn hung_mail_servers_hold_up_nobody_else() {
    let r = running().await;
    for i in 0..31 {
        for m in 0..4 {
            r.hangs(&taken(&format!("h{i}"), &format!("h{i}-{m}")), 2)
                .await;
        }
    }
    let ok = taken("ok", "a");
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        r.goes(&ok).await;
    }
    let left = r.s.all().await.unwrap().len();
    r.end().await;
    assert_eq!(left, 31 * 8, "nothing of the hung ones is dropped");
}

#[tokio::test(start_paused = true)]
async fn a_hung_mail_server_leaves_its_tenants_other_projects_alone() {
    let r = running().await;
    let of = |project: &str, mailbox: &str| Taken {
        tenant: "one".into(),
        ..taken(project, mailbox)
    };
    for m in ["h1", "h2", "h3"] {
        r.hangs(&of("hung", m), 5).await;
    }
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        r.goes(&of("well", "a")).await;
    }
    r.end().await;
}

/// It has three slots at most, and rests as long as a try hung.
#[tokio::test(start_paused = true)]
async fn a_hung_mail_server_with_much_mail_is_tried_now_and_then() {
    let r = running().await;
    for m in 0..10 {
        r.hangs(&taken("hung", &format!("h{m}")), 12).await;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(r.p.offered().len(), PER_VM);
    tokio::time::sleep(HANG).await;
    assert_eq!(r.p.offered().len(), PER_VM, "it rests");
    tokio::time::sleep(rest_for(HANG)).await;
    assert_eq!(r.p.offered().len(), 2 * PER_VM);
    r.goes(&taken("ok", "a")).await;
    let left = r.s.all().await.unwrap().len();
    r.end().await;
    assert_eq!(left, 120);
}

/// A copy the server always fails on doesn't keep the mail behind it.
#[tokio::test(start_paused = true)]
async fn a_copy_that_breaks_the_server_lets_the_next_by() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    p.meets("a", Meets::NoAnswer);
    let to = [taken("p", "a")];
    spool(&s, "in_01", &to, vec![1], 5).await.unwrap();
    spool(&s, "in_02", &to, vec![2], 6).await.unwrap();
    let d = dispatcher(&s, &p);
    d.settle().await;
    assert_eq!(p.offered().len(), 1, "the gate is shut");
    p.deliver.lock().unwrap().clear();
    tokio::time::advance(SERVER_REST + Duration::from_secs(1)).await;
    d.settle().await;
    let ids: Vec<_> = p
        .offered
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.0.in_id.clone())
        .collect();
    assert_eq!(ids, ["in_01", "in_02"]);
}

#[test]
fn a_due_time_from_a_wrong_clock_is_now() {
    assert_eq!(due(5, 100), 5);
    assert_eq!(due(100 + SELDOM, 100), 100 + SELDOM);
    assert_eq!(due(100 + 365 * DAY, 100), 100);
}

/// The clock ran a year ahead while a try failed, and was then put right.
#[tokio::test]
async fn a_queued_copys_due_time_is_mended_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let t = taken("p", "a");
    spool(&s, "in_01", std::slice::from_ref(&t), vec![1], 5)
        .await
        .unwrap();
    s.mark_reported("in_01").await.unwrap();
    let far = now_unix() + 365 * DAY;
    s.keep_copy("in_01", &mailbox_key(&t.mailbox), far, None)
        .await
        .unwrap();
    let d = dispatcher(&s, &p);
    lock(&d.inner.slots).add_missing("in_01", &t.mailbox, "u".into(), far);
    assert!(d.fill().0 == 0, "queued for next year");
    d.settle().await;
    assert_eq!(p.offered(), ["a"]);
}

/// A running dispatcher gets the spool going again by itself, and then delivers what was held.
#[tokio::test(start_paused = true)]
async fn a_failed_write_stops_the_mail_only_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let (stop, rx) = watch::channel(false);
    let run = tokio::spawn(dispatcher(&s, &p).run(rx));
    let to = [taken("p", "a")];
    tokio::time::sleep(Duration::from_secs(1)).await;
    *s.store().fault.lock().unwrap() = Fault::NextIsLost;
    assert!(spool(&s, "in_01", &to, vec![1], 5).await.is_err());
    assert!(!s.takes_mail());
    let t0 = Instant::now();
    while !s.takes_mail() {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(t0.elapsed() < 2 * REOPEN, "still stopped");
    }
    // Now the write after the report fails.
    spool(&s, "in_02", &to, vec![1], 5).await.unwrap();
    *s.store().fault.lock().unwrap() = Fault::NextIsLost;
    while !s.all().await.is_ok_and(|a| a.is_empty()) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(t0.elapsed() < Duration::from_secs(600), "never delivered");
    }
    assert_eq!(p.offered(), ["a"]);
    stop.send(true).unwrap();
    run.await.unwrap();
}

/// A read can be what fails, and with no new mail to notice it.
#[tokio::test(start_paused = true)]
async fn held_mail_goes_on_after_a_failed_read() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    spool(&s, "in_01", &[taken("p", "a")], vec![1], 5)
        .await
        .unwrap();
    *s.store().fault.lock().unwrap() = Fault::Latched;
    let (stop, rx) = watch::channel(false);
    let run = tokio::spawn(dispatcher(&s, &p).run(rx));
    let t0 = Instant::now();
    while p.offered().is_empty() {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(t0.elapsed() < 3 * REOPEN, "never offered");
    }
    stop.send(true).unwrap();
    run.await.unwrap();
}

/// The VM is asked once a minute, however many letters wait for it, and all go once it is back.
#[tokio::test(start_paused = true)]
async fn a_vm_that_is_down_is_asked_for_all_its_mail_at_once() {
    let r = running().await;
    let (down, other) = (taken("p", "a"), taken("q", "b"));
    let reason = "it wakes".into();
    r.p.meets(
        "a",
        Meets::Says(DeliverResponse::Retry { reason, soon: true }),
    );
    for _ in 0..5 {
        r.letter(&down).await;
    }
    // Due times go by the wall clock, which stands still here: so each is asked for once.
    tokio::time::sleep(Duration::from_secs(5 * 60 - 1)).await;
    let asked: Vec<Instant> = {
        let offered = r.p.offered.lock().unwrap();
        offered.iter().map(|(.., at)| *at).collect()
    };
    assert_eq!(asked.len(), 5);
    let apart = asked.windows(2).map(|w| w[1] - w[0]);
    assert!(apart.min().unwrap() >= Duration::from_secs(60));
    r.goes(&other).await;
    r.end().await;
}
