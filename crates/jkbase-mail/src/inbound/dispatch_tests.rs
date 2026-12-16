//! The dispatcher against a scripted server: scheduling, isolation between projects, and the
//! refusals that drop a message.

use std::sync::Mutex;

use async_trait::async_trait;
use jkbase_common::mail_inbound::{MxTlsResponse, RcptResponse};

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

/// `slow`'s app never answers; every other project's is delivered at once. `accepted` answers
/// with `report_code` (0: OK).
#[derive(Default)]
struct Script {
    report_code: u16,
    delivered: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl InboundPolicy for Script {
    async fn rcpt(&self, _: &str) -> Result<RcptResponse, PolicyError> {
        unreachable!()
    }
    async fn accepted(&self, _: &AcceptedReport) -> Result<(), PolicyError> {
        match self.report_code {
            0 => Ok(()),
            c => Err(PolicyError::Final(c)),
        }
    }
    async fn deliver(&self, m: &DeliverMeta, _: &[u8]) -> Result<DeliverResponse, PolicyError> {
        if m.project_id == "slow" {
            std::future::pending::<()>().await;
        }
        self.delivered
            .lock()
            .unwrap()
            .push((m.in_id.clone(), m.project_id.clone()));
        Ok(DeliverResponse::Delivered)
    }
    async fn failed(&self, _: &InboundFailedReport) -> Result<(), PolicyError> {
        Ok(())
    }
    async fn mx_tls(&self) -> Result<Option<MxTlsResponse>, PolicyError> {
        Ok(None)
    }
}

async fn spool_with(dir: &std::path::Path, messages: &[(&str, &str)]) -> Arc<InboundSpool> {
    let spool = Arc::new(
        InboundSpool::open(dir, SpoolBudget::unlimited())
            .await
            .unwrap(),
    );
    for (id, project) in messages {
        let env = InboundEnvelope {
            in_id: (*id).into(),
            envelope_from: "a@b.example".into(),
            remote_ip: "192.0.2.1".into(),
            received_unix: now_unix(),
            auth_results: "mx.example; none".into(),
            size: 1,
            sha256: "00".into(),
            reported: false,
            copies: vec![Copy {
                project_id: (*project).into(),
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
        while script.delivered.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the other project's mail is not held up");
    assert_eq!(
        *script.delivered.lock().unwrap(),
        vec![("in_ff".to_string(), "fast".to_string())]
    );
    {
        let f = d.inner.flight.lock().unwrap();
        assert_eq!(f.per_project.get("slow"), Some(&PER_PROJECT));
    }
    // Another pass starts no third copy for `slow`.
    d.pass().await;
    assert_eq!(
        d.inner.flight.lock().unwrap().per_project.get("slow"),
        Some(&PER_PROJECT)
    );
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
        assert!(script.delivered.lock().unwrap().is_empty());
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
