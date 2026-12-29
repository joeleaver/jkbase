//! The server's part for letters: the mail edge's own code against this server's, in one process.
//! What comes from outside goes to the real mail VM, and what the VM sends to the bridge's port 587
//! ends at a provider that delivers nowhere.

use super::Keeper;
use crate::mail_vm::deliver::Deliverer;
use crate::mail_vm::reconcile::Reconciler;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_attest::{SUBMISSION_ADDR, attest_socket_path};
use jkbase_control::mail::attest::serve_attest;
use jkbase_control::mail::edge::{EdgeState, edge_router};
use jkbase_control::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use jkbase_control::mail::peer::PeerRules;
use jkbase_control::mail::provision::{LocalProvider, provision_pass};
use jkbase_control::store::Store;
use jkbase_mail::api::ApiState;
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::inbound::auth::{AuthOutcome, AuthWord, Authenticator, Verdict};
use jkbase_mail::inbound::mailbox::dispatch::MailboxDispatcher;
use jkbase_mail::inbound::mailbox::spool::MailboxSpool;
use jkbase_mail::inbound::policy::UdsInboundPolicy;
use jkbase_mail::inbound::{InboundHandler, spool::InboundSpool};
use jkbase_mail::policy::UdsPolicyClient;
use jkbase_mail::smtp::{Envelope, Handler, SessionInfo};
use jkbase_mail::spool::Spool;
use jkbase_mail::spool_budget::SpoolBudget;
use jkbase_mail::submission::{self, SubmissionOptions};
use jkbase_mail::worker::Worker;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const SUFFIX: &str = "m.jkbase.test";
/// Who owns the sockets between the edge and the server. Both are this process here, so nobody is
/// asked who they are.
const UID: u32 = 65534;

struct NoApp;

#[async_trait::async_trait]
impl InboundHost for NoApp {
    fn live_inbound(&self, _: &str) -> Option<MailInboundConfig> {
        None
    }
    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: axum::body::Bytes,
    ) -> AppOutcome {
        panic!("a mailbox's mail is no app's")
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

struct Passed;

#[async_trait::async_trait]
impl Authenticator for Passed {
    async fn check(&self, _: IpAddr, _: &str, _: &str, _: &[u8]) -> AuthOutcome {
        AuthOutcome {
            results: "mx.test;\r\n\tdmarc=pass".into(),
            word: AuthWord::Pass,
            verdict: Verdict::Accept,
        }
    }
}

pub(super) struct Edge {
    handler: InboundHandler,
    spool: Arc<MailboxSpool>,
    provider: Arc<CaptureBackend>,
    /// What the gate said to the mail VM's letters, one after the other.
    gate: Arc<Mutex<Vec<String>>>,
    api: Arc<ApiState>,
    /// The bridge's port, while it is open.
    out: Option<(watch::Sender<bool>, JoinHandle<()>)>,
    /// Dropped, what comes in waits.
    _stop: watch::Sender<bool>,
}

impl Edge {
    pub(super) async fn new(
        keeper: &Keeper,
        store: Store,
        data: &Path,
        reconciler: Arc<Reconciler>,
    ) -> Self {
        let (stop, stopped) = watch::channel(false);
        let dir = data.join("edge");
        std::fs::create_dir_all(&dir).unwrap();
        let now = jkbase_control::auth::timestamp();
        provision_pass(&store, &LocalProvider, true, now)
            .await
            .unwrap();

        // In.
        let mut server = InboundEdge::new(store.clone(), Arc::new(NoApp), SUFFIX);
        server.mailboxes = true;
        server.mailbox_host = Some(Deliverer::new(reconciler, Default::default()));
        let sock = dir.join("in.sock");
        let listener = crate::mail_edge::bind(&sock, UID).unwrap();
        let router = inbound_router(Arc::new(server));
        tokio::spawn(crate::mail_edge::serve(listener, UID, router, |_| {
            Some(UID)
        }));
        let policy = Arc::new(UdsInboundPolicy::new(sock));
        let budget = SpoolBudget::new(64 << 20);
        let apps = InboundSpool::open(dir.join("in"), budget.clone()).await;
        let spool = MailboxSpool::open(dir.join("in/mailbox"), budget.clone()).await;
        let spool = Arc::new(spool.unwrap());
        let handler = InboundHandler::new(
            "mx.test",
            policy.clone(),
            Arc::new(Passed),
            Arc::new(apps.unwrap()),
            budget,
            Arc::default(),
        )
        .with_mailboxes(spool.clone());
        let dispatcher = MailboxDispatcher::new(spool.clone(), policy);
        tokio::spawn(dispatcher.run(stopped.clone()));

        // Out.
        let edge = EdgeState::new(store, SUFFIX, Arc::default())
            .with_mailboxes(true)
            .with_host_id(&keeper.platform.lock().await.host_id);
        let edge = Arc::new(edge);
        let sock = dir.join("out.sock");
        let listener = crate::mail_edge::bind(&sock, UID).unwrap();
        let attest = crate::mail_edge::bind_attest(&attest_socket_path(&sock), UID).unwrap();
        let gate = Arc::new(Mutex::new(Vec::new()));
        let heard = gate.clone();
        let router =
            edge_router(edge.clone()).layer(from_fn(move |r, n| hear(heard.clone(), r, n)));
        tokio::spawn(crate::mail_edge::serve(listener, UID, router, |_| {
            Some(UID)
        }));
        let rules = PeerRules::submission();
        tokio::spawn(serve_attest(attest, edge, rules, |_| true));
        let policy = Arc::new(UdsPolicyClient::new(sock));
        let out = Arc::new(Spool::open(dir.join("out")).await.unwrap());
        let provider = Arc::new(CaptureBackend::in_memory());
        let apps = Worker::new(out.clone(), policy.clone(), provider.clone());
        let letters = Worker::letters(out.clone(), policy.clone(), provider.clone());
        let api =
            ApiState::new(policy, out, apps.wake_handle()).with_letters(letters.wake_handle());
        tokio::spawn(letters.run());
        let mut edge = Self {
            handler,
            spool,
            provider,
            gate,
            api: Arc::new(api),
            out: None,
            _stop: stop,
        };
        edge.open().await;
        edge
    }

    async fn open(&mut self) {
        let options = SubmissionOptions {
            hostname: "mail.jkbase.test".into(),
            max_connections: 64,
            per_vm: 8,
            per_tenant: 32,
            drain_grace: Duration::from_secs(1),
        };
        let port = tokio::net::TcpListener::bind(SUBMISSION_ADDR).await;
        let (stop, stopped) = watch::channel(false);
        let serves = submission::run(port.unwrap(), options, self.api.clone(), stopped);
        self.out = Some((stop, tokio::spawn(serves)));
    }

    /// What went out by now, and what the gate said, for whoever asks from a thread of its own.
    pub(super) fn outward(&self) -> impl Fn() -> Value + Send + 'static {
        let (provider, gate) = (self.provider.clone(), self.gate.clone());
        move || {
            let sent = provider.captured().into_iter();
            let sent = sent.map(|c| String::from_utf8_lossy(&c.raw).into_owned());
            json!({"sent": sent.collect::<Vec<_>>(), "gate": *gate.lock().unwrap()})
        }
    }

    pub(super) async fn does(&mut self, command: &str) -> Value {
        match command {
            "out on" => {
                self.open().await;
                Value::Null
            }
            "out off" => {
                let (stop, serves) = self.out.take().expect("the port is open");
                stop.send(true).unwrap();
                serves.await.unwrap();
                Value::Null
            }
            "state" => {
                let waiting = self.spool.all().await.unwrap();
                let mut state = self.outward()();
                state["waiting"] = json!(waiting.iter().map(|e| e.copies.len()).sum::<usize>());
                state
            }
            letter => {
                let (subject, to) = letter
                    .split_once(' ')
                    .unwrap_or((letter, super::access::JO));
                json!(self.receives(subject, to).await)
            }
        }
    }

    /// A letter from outside: the code the sender is told.
    async fn receives(&self, subject: &str, to: &str) -> u16 {
        let info = SessionInfo {
            peer: "192.0.2.7".parse().unwrap(),
            helo: "mail.else.example".into(),
            esmtp: true,
            tls: true,
            authenticated: false,
        };
        let mut envelope = Envelope {
            from: "ann@else.example".into(),
            smtputf8: false,
            size: 0,
            recipients: Vec::new(),
            charge: None,
        };
        let rcpt = match self.handler.rcpt(&(), &info, &envelope, to).await {
            Ok(rcpt) => rcpt,
            Err(no) => return no.code,
        };
        envelope.recipients.push((to.into(), rcpt));
        // "words-<n>-<size>": the text of that letter of `client.rs`.
        let mut said = subject.split('-').skip(1).map(str::parse);
        let text = match (subject.starts_with("words-"), said.next(), said.next()) {
            (true, Some(Ok(n)), Some(Ok(size))) => {
                let letter = super::client::letter(n, size as usize);
                letter.split_once("\r\n\r\n").unwrap().1.to_string()
            }
            _ => "hi\r\n".into(),
        };
        let letter = format!(
            "From: ann@else.example\r\nTo: {to}\r\nSubject: {subject}\r\n\
             Message-ID: <{subject}@else.example>\r\n\r\n{text}"
        );
        let letter = letter.into_bytes();
        let said = self.handler.data(&mut (), &info, envelope, letter).await;
        said.code
    }
}

/// Notes what the gate answers a letter.
async fn hear(
    heard: Arc<Mutex<Vec<String>>>,
    request: Request,
    next: Next,
) -> axum::response::Response {
    let asks = request.uri().path().ends_with("authorize");
    let answer = next.run(request).await;
    if !asks {
        return answer;
    }
    let (head, body) = answer.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    let said: Value = serde_json::from_slice(&body).unwrap_or_default();
    let said = said["result"].as_str().unwrap_or("nothing").to_string();
    heard.lock().unwrap().push(said);
    axum::response::Response::from_parts(head, Body::from(body))
}
