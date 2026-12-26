//! The SES event poller's test kit: complaints, a clock both sides share, and a server that
//! fails on demand.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_common::mail_edge::*;
use jkbase_mail::events::{MemoryQueue, Poller};
use jkbase_mail::policy::{PolicyClient, PolicyError};
use serde_json::{Value, json};

use super::{sns_notification, verifier};

pub fn complaint(pid: &str) -> Value {
    json!({"eventType": "Complaint", "mail": {"messageId": pid, "timestamp": "2026-12-15T10:00:00.000Z"},
    "complaint": {"complainedRecipients": [{"emailAddress": "a@example.org"}],
                  "timestamp": "2026-12-15T10:00:00.000Z"}})
}

/// A complaint as SES publishes it for a project's tenant (the poller shares its hand by it).
pub fn complaint_from(pid: &str, tenant: &str) -> Value {
    let mut v = complaint(pid);
    v["mail"]["tags"] =
        json!({"ses:tenant": [tenant], "ses:configuration-set": [format!("{tenant}-tx")]});
    v
}

/// Queue a signed notification of `event`; its queue id.
pub fn push_event(q: &MemoryQueue, notification_id: &str, event: &Value) -> String {
    q.push(String::from_utf8(sns_notification(notification_id, event)).unwrap())
}

/// A poller over `q` reporting to `policy`.
pub fn poller(q: &Arc<MemoryQueue>, policy: Arc<dyn PolicyClient>) -> Poller {
    Poller::new(q.clone(), Arc::new(verifier()), policy)
}

/// `d` passes for both the queue (visibility runs out) and the poller (what it holds ages).
pub fn elapse(q: &MemoryQueue, p: &Poller, d: Duration) {
    q.advance(d);
    p.age_held(d);
}

pub type EventHook = Box<dyn Fn(usize) + Send + Sync>;

/// The real server, but `event` fails retryably while `down` (and `health` and
/// `submitted_letter` too), or always for
/// provider ids starting with `fails_for` (the server up, those events failing): our side
/// failing, not the message.
pub struct Flaky {
    pub inner: Arc<dyn PolicyClient>,
    pub down: std::sync::atomic::AtomicBool,
    /// Answer `Unknown` (no send has the id yet) without asking the server.
    pub unknown: std::sync::atomic::AtomicBool,
    pub fails_for: Option<String>,
    /// `submitted_letter` never returns; `reporting` is told when it is called.
    pub hangs: std::sync::atomic::AtomicBool,
    pub reporting: tokio::sync::Notify,
    /// The server knows none of the tickets it issued, as after a restart.
    pub loses_tickets: std::sync::atomic::AtomicBool,
    /// Gives no answer about this recipient of a letter.
    pub silent_on: Mutex<Option<String>>,
    pub ids: Mutex<Ids>,
    pub events: std::sync::atomic::AtomicUsize,
    pub healths: std::sync::atomic::AtomicUsize,
    /// Called on every `event`, with the call's number (from 1).
    pub on_event: Mutex<Option<EventHook>>,
}

/// What a question about letters' ids meets.
#[derive(Clone, Copy, PartialEq)]
pub enum Ids {
    Asked,
    Refused,
    Hang,
}

impl Flaky {
    pub fn new(inner: Arc<dyn PolicyClient>, down: bool, fails_for: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            down: down.into(),
            unknown: false.into(),
            fails_for,
            hangs: false.into(),
            reporting: Default::default(),
            loses_tickets: false.into(),
            silent_on: Mutex::new(None),
            ids: Mutex::new(Ids::Asked),
            events: 0.into(),
            healths: 0.into(),
            on_event: Mutex::new(None),
        })
    }
    pub fn set_unknown(&self, u: bool) {
        self.unknown.store(u, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn set_down(&self, d: bool) {
        self.down.store(d, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn events(&self) -> usize {
        self.events.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl PolicyClient for Flaky {
    async fn key(&self, k: &str) -> Result<KeyResponse, PolicyError> {
        self.inner.key(k).await
    }
    async fn attest(
        &self,
        op: u8,
        sock: std::os::fd::BorrowedFd<'_>,
    ) -> Result<jkbase_common::mail_attest::AttestResponse, PolicyError> {
        self.inner.attest(op, sock).await
    }
    async fn authorize(&self, r: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError> {
        let mut r = r.clone();
        if self.loses_tickets.load(std::sync::atomic::Ordering::SeqCst) {
            r.gateway_ticket = Some("lost".into());
        }
        self.inner.authorize(&r).await
    }
    async fn letter_recipient(
        &self,
        ticket: &str,
        to: &str,
    ) -> Result<LetterRecipientResponse, PolicyError> {
        if self.silent_on.lock().unwrap().as_deref() == Some(to) {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.letter_recipient(ticket, to).await
    }
    async fn release(&self, id: &str) -> Result<(), PolicyError> {
        self.inner.release(id).await
    }
    async fn check(&self, id: &str) -> Result<CheckResponse, PolicyError> {
        self.inner.check(id).await
    }
    async fn submitted_letter(
        &self,
        id: &str,
        to: &[String],
        pid: &str,
        message_id: Option<&str>,
    ) -> Result<(), PolicyError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        if self.hangs.load(std::sync::atomic::Ordering::SeqCst) {
            self.reporting.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner.submitted_letter(id, to, pid, message_id).await
    }
    async fn letter_ids(
        &self,
        r: &jkbase_common::mail_letter_ids::LetterIdsRequest,
    ) -> Result<std::collections::BTreeMap<String, String>, PolicyError> {
        let meets = *self.ids.lock().unwrap();
        match meets {
            Ids::Asked => self.inner.letter_ids(r).await,
            Ids::Refused => Err(PolicyError::Final(400)),
            Ids::Hang => std::future::pending().await,
        }
    }
    async fn submitted(&self, id: &str, to: &str, pid: &str) -> Result<(), PolicyError> {
        self.inner.submitted(id, to, pid).await
    }
    async fn failed(&self, id: &str, to: Option<&str>, why: &str) -> Result<(), PolicyError> {
        self.inner.failed(id, to, why).await
    }
    async fn event(&self, ev: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        let n = self
            .events
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if let Some(f) = &*self.on_event.lock().unwrap() {
            f(n);
        }
        if self.unknown.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(EventOutcome::Unknown);
        }
        if self.down.load(std::sync::atomic::Ordering::SeqCst)
            || self
                .fails_for
                .as_deref()
                .is_some_and(|f| ev.provider_message_id.starts_with(f))
        {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.event(ev).await
    }
    async fn health(&self) -> Result<(), PolicyError> {
        self.healths
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PolicyError::Retryable("connect: no such file".into()));
        }
        self.inner.health().await
    }
}
