use super::super::script::{Meets, Script, open, spool, taken};
use super::super::store::Fault;
use super::*;
use jkbase_common::mail_inbound::MailboxTarget;

const DAY: u64 = 86_400;

fn no() -> DeliverResponse {
    DeliverResponse::Retry { reason: "r".into() }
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

#[tokio::test]
async fn a_message_without_its_body_keeps_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let to = [taken("p", "a")];
    spool(&s, "in_01", &to, vec![1], now_unix()).await.unwrap();
    spool(&s, "in_02", &to, vec![2], now_unix()).await.unwrap();
    std::fs::remove_file(dir.path().join("bodies/in_01")).unwrap();
    dispatcher(&s, &p).settle().await;
    assert_eq!(p.offered().len(), 1, "the mail behind it went");
    let left = s.all().await.unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].in_id == "in_01" && left[0].copies[0].next_attempt_unix > now_unix() + 3600);
}

/// Mail servers that hang, of more tenants than there are slots, leave another tenant's mail
/// waiting for one release at most; and a tenant's own never take more than its share.
#[tokio::test(start_paused = true)]
async fn hung_mail_servers_hold_up_nobody_else() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let hang = Duration::from_secs(80);
    let mut n = 0;
    for m in ["h1", "h2", "h3"] {
        p.meets(m, Meets::Hangs(hang));
        for _ in 0..4 {
            n += 1;
            spool(&s, &format!("in_{n:02x}"), &[taken("hung", m)], vec![1], 5)
                .await
                .unwrap();
        }
    }
    let (stop, rx) = watch::channel(false);
    let d = dispatcher(&s, &p);
    let run = tokio::spawn(d.clone().run(rx));
    let wait_for = async |mailbox: &str| {
        let t0 = Instant::now();
        while !p.offered().iter().any(|m| m == mailbox) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        t0.elapsed()
    };
    while p.offered().len() < PER_TENANT {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        p.offered().len(),
        PER_TENANT,
        "one tenant's share, one a mailbox"
    );
    spool(&s, "in_a1", &[taken("ok", "a")], vec![1], now_unix())
        .await
        .unwrap();
    assert!(wait_for("a").await < Duration::from_secs(1));
    for i in 0..8 {
        let m = format!("x{i}");
        p.meets(&m, Meets::Hangs(hang));
        spool(&s, &format!("in_b{i}"), &[taken(&m, &m)], vec![1], 5)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    spool(&s, "in_a2", &[taken("ok2", "b")], vec![1], now_unix())
        .await
        .unwrap();
    assert!(wait_for("b").await <= hang);
    stop.send(true).unwrap();
    run.await.unwrap();
    // What was cut is there for the next start.
    assert_eq!(s.all().await.unwrap().len(), n + 8);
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
    let key = CopyKey {
        in_id: "in_01".into(),
        project: mailbox_key(&t.mailbox),
        recipient: String::new(),
    };
    lock(&d.inner.sched).add_missing(key, "u".into(), far);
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

/// Its next mail waits as long as the try that hung, though slots are free.
#[tokio::test(start_paused = true)]
async fn a_tenant_rests_after_a_hang() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let p = Arc::new(Script::default());
    let hang = Duration::from_secs(80);
    for (i, m) in ["h1", "h2", "h3"].into_iter().enumerate() {
        p.meets(m, Meets::Hangs(hang));
        spool(&s, &format!("in_{i}"), &[taken("hung", m)], vec![1], 5)
            .await
            .unwrap();
    }
    let (stop, rx) = watch::channel(false);
    let run = tokio::spawn(dispatcher(&s, &p).run(rx));
    let starts = || -> Vec<Instant> { p.offered.lock().unwrap().iter().map(|o| o.2).collect() };
    while starts().len() < 3 {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let (first, third) = (starts()[0], starts()[2]);
    assert!(
        third - first >= hang + rest_for(hang),
        "{:?}",
        third - first
    );
    stop.send(true).unwrap();
    run.await.unwrap();
}
