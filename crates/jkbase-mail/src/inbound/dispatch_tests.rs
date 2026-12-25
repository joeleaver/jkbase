//! The dispatcher against a scripted server: scheduling, isolation between projects, and the
//! refusals that drop a message.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use jkbase_common::mail_inbound::{
    InboundReserveRequest, InboundReserveResponse, MailboxTarget, MxTlsResponse, RcptResponse,
};

use super::super::schedule::FAULT_REST;
use super::*;
use crate::spool_budget::SpoolBudget;

#[test]
fn backoff_doubles_to_an_hour() {
    assert_eq!(backoff(0), 60);
    assert_eq!(backoff(1), 120);
    assert_eq!(backoff(5), 1920);
    assert_eq!(backoff(6), 3600);
    assert_eq!(backoff(40), 3600);
}

/// Every project's app answers at once, except: `slow*` never answers (or, with `hang`, defers
/// after that long); `boom` panics the first time; with `down`, the server is unreachable.
/// `accepted` answers with `report_code` (0: OK).
#[derive(Default)]
struct Script {
    report_code: u16,
    hang: Option<Duration>,
    down: bool,
    boomed: AtomicBool,
    calls: AtomicUsize,
    delivered: Mutex<Vec<(String, String, Instant)>>,
}

impl Script {
    fn delivered(&self) -> Vec<(String, String)> {
        let d = self.delivered.lock().unwrap();
        d.iter().map(|(i, p, _)| (i.clone(), p.clone())).collect()
    }
}

#[async_trait]
impl InboundPolicy for Script {
    async fn rcpt(&self, _: &str) -> Result<RcptResponse, PolicyError> {
        unreachable!()
    }
    async fn reserve(
        &self,
        _: &InboundReserveRequest,
    ) -> Result<InboundReserveResponse, PolicyError> {
        unreachable!()
    }
    async fn release(&self, _: &str, _: &[MailboxTarget]) -> Result<(), PolicyError> {
        unreachable!()
    }
    async fn accepted(&self, _: &AcceptedReport) -> Result<(), PolicyError> {
        match self.report_code {
            0 => Ok(()),
            c => Err(PolicyError::Final(c)),
        }
    }
    async fn deliver(&self, m: &DeliverMeta, _: &[u8]) -> Result<DeliverResponse, PolicyError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.down {
            return Err(PolicyError::Retryable("connection refused".into()));
        }
        if m.project_id.starts_with("slow") {
            let Some(d) = self.hang else {
                return std::future::pending().await;
            };
            tokio::time::sleep(d).await;
            return Ok(DeliverResponse::Retry {
                reason: "app timed out".into(),
            });
        }
        if m.project_id == "boom" && !self.boomed.swap(true, Ordering::SeqCst) {
            panic!("a bug in the delivery path");
        }
        self.delivered.lock().unwrap().push((
            m.in_id.clone(),
            m.project_id.clone(),
            Instant::now(),
        ));
        Ok(DeliverResponse::Delivered)
    }
    async fn failed(&self, _: &InboundFailedReport) -> Result<(), PolicyError> {
        Ok(())
    }
    async fn mx_tls(&self) -> Result<Option<MxTlsResponse>, PolicyError> {
        Ok(None)
    }
    async fn unsubscribe_mailto(
        &self,
        _: &str,
    ) -> Result<jkbase_common::mail_marketing::UnsubResponse, PolicyError> {
        unreachable!("the dispatcher never unsubscribes")
    }
}

async fn open_spool(dir: &std::path::Path) -> Arc<InboundSpool> {
    Arc::new(
        InboundSpool::open(dir, SpoolBudget::unlimited())
            .await
            .unwrap(),
    )
}

/// Spool one message `id` for `project` of `tenant` (`""`: none recorded).
async fn spool_one(spool: &InboundSpool, id: &str, project: &str, tenant: &str) {
    let env = InboundEnvelope {
        in_id: id.into(),
        envelope_from: "a@b.example".into(),
        remote_ip: "192.0.2.1".into(),
        received_unix: now_unix(),
        auth_results: "mx.example; none".into(),
        size: 1,
        sha256: "00".into(),
        reported: false,
        copies: vec![Copy {
            project_id: project.into(),
            tenant: tenant.into(),
            recipient: format!("x@{project}.example"),
            attempts: 0,
            next_attempt_unix: 0,
        }],
    };
    spool
        .accept(env, &[(project, 1 << 20)], vec![b'm'])
        .await
        .unwrap();
}

async fn spool_with(dir: &std::path::Path, messages: &[(&str, &str)]) -> Arc<InboundSpool> {
    let spool = open_spool(dir).await;
    for (id, project) in messages {
        spool_one(&spool, id, project, "").await;
    }
    spool
}

/// A project whose app hangs holds at most its own share of the slots: mail for others,
/// spooled after it, is still delivered at once.
#[tokio::test]
async fn a_hanging_app_delays_only_its_own_project() {
    let dir = tempfile::tempdir().unwrap();
    let mut msgs: Vec<(String, &str)> = (0..20).map(|i| (format!("in_{i:02x}"), "slow")).collect();
    msgs.push(("in_ff".into(), "fast"));
    let msgs: Vec<(&str, &str)> = msgs.iter().map(|(i, p)| (i.as_str(), *p)).collect();
    let spool = spool_with(dir.path(), &msgs).await;
    let script = Arc::new(Script::default());
    let d = Dispatcher::new(spool.clone(), script.clone(), Arc::new(Notify::new()));
    d.pass().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while script.delivered().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the other project's mail is not held up");
    assert_eq!(
        script.delivered(),
        vec![("in_ff".to_string(), "fast".to_string())]
    );
    let held = || lock(&d.inner.sched).per_unit.get("p:slow").copied();
    assert_eq!(held(), Some(PER_TENANT));
    // Another pass starts no third copy for `slow`.
    d.pass().await;
    assert_eq!(held(), Some(PER_TENANT));
    // `fast`'s copy settles (the spool update follows the answer); `slow`'s stay spooled.
    tokio::time::timeout(Duration::from_secs(5), async {
        while spool.all().await.unwrap().len() != 20 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fast's copy settles, slow's stay");
}

/// Only a `409` drops a message; another refusal leaves it spooled to be reported again.
#[tokio::test]
async fn only_a_409_report_drops_the_message() {
    for (code, kept) in [(409, 0), (400, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool_with(dir.path(), &[("in_01", "fast")]).await;
        let script = Arc::new(Script {
            report_code: code,
            ..Default::default()
        });
        let d = Dispatcher::new(spool.clone(), script.clone(), Arc::new(Notify::new()));
        d.settle().await;
        assert_eq!(spool.all().await.unwrap().len(), kept, "HTTP {code}");
        assert!(script.delivered().is_empty());
    }
}

/// A body that's gone can never be delivered: the message is dropped, not retried forever.
#[tokio::test]
async fn a_missing_body_drops_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let spool = spool_with(dir.path(), &[("in_01", "fast")]).await;
    std::fs::remove_file(dir.path().join("bodies").join("in_01")).unwrap();
    let d = Dispatcher::new(
        spool.clone(),
        Arc::new(Script::default()),
        Arc::new(Notify::new()),
    );
    assert_eq!(d.settle().await, None);
    assert!(spool.all().await.unwrap().is_empty());
}

/// The server is down: the first pass meets it, and the next starts nothing until the gate's
/// wait is over. `settle` ends, with that time (it used to spin, rereading bodies, forever).
#[tokio::test]
async fn an_outage_holds_the_next_try_back() {
    let dir = tempfile::tempdir().unwrap();
    let spool = open_spool(dir.path()).await;
    for i in 0..20 {
        spool_one(&spool, &format!("in_{i:02x}"), &format!("p{}", i % 10), "").await;
    }
    let script = Arc::new(Script {
        down: true,
        ..Default::default()
    });
    let d = Dispatcher::new(spool.clone(), script.clone(), Arc::new(Notify::new()));
    let next = tokio::time::timeout(Duration::from_secs(10), d.settle())
        .await
        .expect("settle ends under an outage")
        .expect("the copies wait");
    assert!(next > now_unix(), "not before the gate's wait");
    let tried = script.calls.load(Ordering::SeqCst);
    assert!((1..=CONCURRENCY).contains(&tried), "{tried} tries");
    // Right away again: nothing is tried.
    d.pass().await;
    d.idle().await;
    assert_eq!(script.calls.load(Ordering::SeqCst), tried);
    assert_eq!(
        spool.all().await.unwrap().len(),
        20,
        "no attempt counted, nothing dropped"
    );
    assert!(
        spool
            .all()
            .await
            .unwrap()
            .iter()
            .all(|e| e.copies[0].attempts == 0)
    );
}

/// The dispatcher's run loop, until the returned sender is dropped.
fn running(d: &Dispatcher) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = watch::channel(false);
    (tx, tokio::spawn(d.clone().run(rx)))
}

/// Wait (virtual time) until `project` has a delivery; when, from `t0`.
async fn delivered_after(script: &Script, project: &str, t0: Instant) -> Duration {
    tokio::time::timeout(Duration::from_secs(3600), async {
        loop {
            let found = {
                let d = script.delivered.lock().unwrap();
                d.iter()
                    .find(|(_, p, _)| p == project)
                    .map(|(_, _, at)| *at)
            };
            if let Some(at) = found {
                return at - t0;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("delivered at last")
}

/// One tenant with five projects whose apps hang, mailing them all the time, never holds a slot
/// another tenant needs: the other's mail, arriving after, is delivered at once.
#[tokio::test(start_paused = true)]
async fn one_tenant_cannot_delay_another() {
    let dir = tempfile::tempdir().unwrap();
    let spool = open_spool(dir.path()).await;
    for p in 0..5 {
        for i in 0..20 {
            spool_one(
                &spool,
                &format!("in_{p}{i:02x}"),
                &format!("slow{p}"),
                "evil",
            )
            .await;
        }
    }
    let script = Arc::new(Script {
        hang: Some(Duration::from_secs(60)),
        ..Default::default()
    });
    let wake = Arc::new(Notify::new());
    let d = Dispatcher::new(spool.clone(), script.clone(), wake.clone());
    let (stop, run) = running(&d);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        lock(&d.inner.sched).per_unit.get("t:evil"),
        Some(&PER_TENANT)
    );
    let t0 = Instant::now();
    spool_one(&spool, "in_ff", "fast", "good").await;
    wake.notify_one();
    let took = delivered_after(&script, "fast", t0).await;
    assert!(took <= MIN_RESCAN + Duration::from_secs(1), "{took:?}");
    stop.send(true).unwrap();
    run.await.unwrap();
}

/// Six tenants whose apps hang fill every slot; a seventh's mail, arriving after, starts at the
/// first slot released (one hang, 60 s), however much the six keep queued.
#[tokio::test(start_paused = true)]
async fn many_hanging_tenants_delay_another_by_one_release_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let spool = open_spool(dir.path()).await;
    for t in 0..6 {
        for i in 0..20 {
            spool_one(
                &spool,
                &format!("in_{t}{i:02x}"),
                &format!("slow{t}"),
                &format!("h{t}"),
            )
            .await;
        }
    }
    let hang = Duration::from_secs(60);
    let script = Arc::new(Script {
        hang: Some(hang),
        ..Default::default()
    });
    let wake = Arc::new(Notify::new());
    let d = Dispatcher::new(spool.clone(), script.clone(), wake.clone());
    let (stop, run) = running(&d);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        lock(&d.inner.sched).flight.len(),
        CONCURRENCY,
        "every slot hangs"
    );
    let t0 = Instant::now();
    // `in_ff`: last in spool order.
    spool_one(&spool, "in_ff", "fast", "good").await;
    wake.notify_one();
    let took = delivered_after(&script, "fast", t0).await;
    assert!(took <= hang, "{took:?}");
    stop.send(true).unwrap();
    run.await.unwrap();
}

/// A delivery that panics hands its slot back: `idle` returns, the project isn't wedged (after
/// its rest its copy is tried again and delivered), and others' mail is untouched.
#[tokio::test(start_paused = true)]
async fn a_panic_does_not_wedge_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let spool = spool_with(dir.path(), &[("in_01", "boom"), ("in_02", "fast")]).await;
    let script = Arc::new(Script::default());
    let d = Dispatcher::new(spool.clone(), script.clone(), Arc::new(Notify::new()));
    let next = tokio::time::timeout(Duration::from_secs(5), d.settle())
        .await
        .expect("idle returns after a panic")
        .expect("boom's copy waits out its rest");
    assert!(next >= now_unix());
    {
        let s = lock(&d.inner.sched);
        assert!(s.flight.is_empty() && s.per_unit.is_empty());
    }
    assert_eq!(script.delivered(), vec![("in_02".into(), "fast".into())]);
    assert_eq!(
        spool.all().await.unwrap().len(),
        1,
        "boom's copy is still spooled"
    );
    tokio::time::advance(FAULT_REST).await;
    assert_eq!(d.settle().await, None);
    assert!(spool.all().await.unwrap().is_empty());
    assert_eq!(script.delivered().len(), 2);
}
