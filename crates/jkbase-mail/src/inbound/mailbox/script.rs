//! A scripted server for the tests of this module.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use http_body_util::BodyExt;
use jkbase_common::mail_inbound::*;
use jkbase_common::mail_letter_ids::{LetterIdsFor, LetterIdsRequest};
use jkbase_common::mail_marketing::UnsubResponse;
use tokio::time::Instant;

use super::Taken;
use super::spool::{MailboxCopy, MailboxEnvelope, MailboxSpool, ceilings};
use super::upload::Spooled;
use crate::inbound::policy::InboundPolicy;
use crate::now_unix;
use crate::policy::PolicyError;

type Answer<T> = Result<T, PolicyError>;

/// What a delivery meets.
#[derive(Clone)]
pub enum Meets {
    Says(DeliverResponse),
    Status(u16),
    NoAnswer,
    /// No answer after so long.
    Hangs(Duration),
}

/// What a question about ids meets.
pub enum Ids {
    /// `(mbx_id, the provider's, the writer's)`.
    Known(Vec<(String, String, String)>),
    Fails(PolicyError),
    Hangs,
}

impl Default for Ids {
    fn default() -> Self {
        Self::Known(Vec::new())
    }
}

#[derive(Default)]
pub struct Script {
    /// By mailbox id; `Delivered` where there's nothing.
    pub deliver: Mutex<HashMap<String, Meets>>,
    /// By recipient.
    pub rcpt: Mutex<HashMap<String, RcptResponse>>,
    /// `None`: OK, or reserved.
    pub accepted: Mutex<Option<PolicyError>>,
    pub reserve: Mutex<Option<Answer<InboundReserveResponse>>>,
    pub release_fails: Mutex<u32>,
    /// A file that is cut to nothing once its upload has begun.
    pub cuts: Mutex<Option<std::path::PathBuf>>,

    pub ids: Mutex<Ids>,

    pub asked: Mutex<Vec<LetterIdsRequest>>,
    pub offered: Mutex<Vec<(DeliverMeta, Vec<u8>, Instant)>>,
    pub reported: Mutex<Vec<AcceptedReport>>,
    pub reserved: Mutex<Vec<InboundReserveRequest>>,
    pub released: Mutex<Vec<(String, Vec<MailboxTarget>)>>,
}

impl Script {
    pub fn meets(&self, mailbox: &str, m: Meets) {
        self.deliver.lock().unwrap().insert(mailbox.into(), m);
    }

    /// The mailboxes offered a copy, in order.
    pub fn offered(&self) -> Vec<String> {
        let o = self.offered.lock().unwrap();
        o.iter()
            .map(|(m, ..)| m.mailbox.as_ref().unwrap().mailbox_id.clone())
            .collect()
    }
}

#[async_trait]
impl InboundPolicy for Script {
    async fn rcpt(&self, to: &str) -> Answer<RcptResponse> {
        Ok(self.rcpt.lock().unwrap()[to].clone())
    }
    async fn reserve(&self, r: &InboundReserveRequest) -> Answer<InboundReserveResponse> {
        self.reserved.lock().unwrap().push(r.clone());
        let said = self.reserve.lock().unwrap().take();
        said.unwrap_or(Ok(InboundReserveResponse::Reserved))
    }
    async fn release(&self, in_id: &str, of: &[MailboxTarget]) -> Answer<()> {
        self.released
            .lock()
            .unwrap()
            .push((in_id.into(), of.to_vec()));
        let mut fails = self.release_fails.lock().unwrap();
        if *fails > 0 {
            *fails -= 1;
            return Err(PolicyError::Retryable("down".into()));
        }
        Ok(())
    }
    async fn accepted(&self, r: &AcceptedReport) -> Answer<()> {
        self.reported.lock().unwrap().push(r.clone());
        match &*self.accepted.lock().unwrap() {
            None => Ok(()),
            Some(PolicyError::Final(c)) => Err(PolicyError::Final(*c)),
            Some(_) => Err(PolicyError::Retryable("down".into())),
        }
    }
    async fn deliver(&self, m: &DeliverMeta, body: &[u8]) -> Answer<DeliverResponse> {
        let mailbox = &m.mailbox.as_ref().expect("a mailbox's copy").mailbox_id;
        let meets = self.deliver.lock().unwrap().get(mailbox).cloned();
        self.offered
            .lock()
            .unwrap()
            .push((m.clone(), body.to_vec(), Instant::now()));
        match meets.unwrap_or(Meets::Says(DeliverResponse::Delivered)) {
            Meets::Says(r) => Ok(r),
            Meets::Status(c) => Err(PolicyError::Final(c)),
            Meets::NoAnswer => Err(PolicyError::Retryable("unreadable answer".into())),
            Meets::Hangs(d) => {
                tokio::time::sleep(d).await;
                Err(PolicyError::Retryable("timed out".into()))
            }
        }
    }
    async fn deliver_spooled(&self, m: &DeliverMeta, body: Spooled) -> Answer<DeliverResponse> {
        let body = body.upload(Vec::new());
        if let Some(file) = self.cuts.lock().unwrap().take() {
            std::fs::write(file, b"").unwrap();
        }
        match body.collect().await {
            Ok(b) => self.deliver(m, &b.to_bytes()).await,
            Err(e) => Err(PolicyError::Retryable(e.to_string())),
        }
    }
    async fn letter_ids(&self, r: &LetterIdsRequest) -> Answer<BTreeMap<String, String>> {
        self.asked.lock().unwrap().push(r.clone());
        let LetterIdsFor::Mailbox(m) = &r.of else {
            panic!("not a letter's")
        };
        let known = match &*self.ids.lock().unwrap() {
            Ids::Known(known) => Some(known.clone()),
            Ids::Fails(PolicyError::Final(c)) => return Err(PolicyError::Final(*c)),
            Ids::Fails(_) => return Err(PolicyError::Retryable("down".into())),
            Ids::Hangs => None,
        };
        let Some(known) = known else {
            return std::future::pending().await;
        };
        let ours = known
            .into_iter()
            .filter(|(mbx, id, _)| *mbx == m.mbx_id && r.ids.contains(id));
        Ok(ours.map(|(_, id, own)| (id, own)).collect())
    }
    async fn failed(&self, _: &InboundFailedReport) -> Answer<()> {
        panic!("a mailbox's copy never fails for good")
    }
    async fn mx_tls(&self) -> Answer<Option<MxTlsResponse>> {
        Ok(None)
    }
    async fn unsubscribe_mailto(&self, _: &str) -> Answer<UnsubResponse> {
        unreachable!()
    }
}

/// Mailbox `mailbox` of project `project`, whose spool ceiling is 1 MiB. It has room for any message
/// it takes.
pub fn taken(project: &str, mailbox: &str) -> Taken {
    Taken {
        project_id: project.into(),
        tenant: format!("t-{project}"),
        mailbox: MailboxTarget {
            mbx_id: format!("mbx-{project}"),
            mailbox_id: mailbox.into(),
        },
        max_size: 100_000,
        room: 1 << 30,
        queued_bytes_max: 1 << 20,
        mailbox_queued_bytes_max: 1 << 18,
    }
}

/// Spool `body` for each of `to`, received at `at`.
pub async fn spool(
    s: &MailboxSpool,
    id: &str,
    to: &[Taken],
    body: Vec<u8>,
    at: u64,
) -> Result<(), crate::inbound::spool::InboundSpoolError> {
    let env = MailboxEnvelope {
        in_id: id.into(),
        envelope_from: "a@b.example".into(),
        remote_ip: "192.0.2.1".into(),
        received_unix: at,
        auth_results: "mx.example; none".into(),
        size: body.len() as u64,
        sha256: sha256_hex(&body),
        cost: 0,
        reported: false,
        body_missing_since: None,
        body_damage: None,
        copies: to
            .iter()
            .map(|t| MailboxCopy {
                project_id: t.project_id.clone(),
                tenant: t.tenant.clone(),
                mailbox: t.mailbox.clone(),
                recipients: vec!["x@acme.example".into()],
                attempts: 0,
                next_attempt_unix: at.min(now_unix()),
                set_aside: false,
            })
            .collect(),
    };
    s.accept(env, &to.iter().flat_map(ceilings).collect(), body)
        .await
}

pub async fn open(dir: &std::path::Path) -> Arc<MailboxSpool> {
    let budget = crate::spool_budget::SpoolBudget::unlimited();
    Arc::new(MailboxSpool::open(dir, budget).await.unwrap())
}
