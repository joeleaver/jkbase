//! The e2e harness: the REAL server side of the edge protocol (a temp `jkbase_control` store and
//! its `edge_router` on a Unix socket), the edge API in-process, a `CaptureBackend`, a worker
//! driven tick by tick on an injected clock, and the SES event poller over an in-memory queue.

#![allow(dead_code)]

pub mod events;
pub mod gateway;
pub mod letters;
pub mod marketing;
pub mod smtp;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use http_body_util::BodyExt;
use jkbase_common::mail_attest::attest_socket_path;
use jkbase_common::mail_edge::Stream;
use jkbase_control::mail::attest::serve_attest;
use jkbase_control::mail::dkim::{DkimKey, Selector};
use jkbase_control::mail::edge::{EdgeState, edge_router};
use jkbase_control::mail::peer::PeerRules;
use jkbase_control::store::*;
use jkbase_mail::api::{self, ApiState};
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::events::{MemoryQueue, PassStats, Poller};
use jkbase_mail::policy::{PolicyClient, UdsPolicyClient};
use jkbase_mail::sns::{CertFetcher, SnsConfig, SnsVerifier};
use jkbase_mail::spool::Spool;
use jkbase_mail::worker::Worker;
use rsa::RsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::signature::{SignatureEncoding, Signer};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt as _;

pub const SUFFIX: &str = "m.jkbase.test";
pub const PROJECT: &str = "p1";
pub const TENANT: &str = "t1";
pub const HOST: &str = "acme.example";
pub const REGION: &str = "ca-central-1";
pub const TOPIC: &str = "arn:aws:sns:ca-central-1:123456789012:jkbase-mail-events";
const CERT_URL: &str =
    "https://sns.ca-central-1.amazonaws.com/SimpleNotificationService-0123456789abcdef.pem";

/// What the provider was last told of [`PROJECT`]'s pauses, on every stream it has.
pub fn provider_paused(store: &Store, paused: bool) {
    let id = store.get_mail_outbound(PROJECT).unwrap().unwrap().mail_id;
    let mut p = store.get_mail_provisioned(&id).unwrap().unwrap();
    p.provider_paused = p.streams.iter().map(|s| (*s, paused)).collect();
    store.put_mail_provisioned(&p).unwrap();
}

/// A provider that a pause reaches while a submission is on its way there: the submission is
/// refused like a bad message.
pub struct Overtaken(pub Store);

#[async_trait::async_trait]
impl DeliveryBackend for Overtaken {
    async fn submit(&self, _: &Submission<'_>) -> Result<String, SubmitError> {
        self.0
            .pause_mail_outbound(PROJECT, None, "", now())
            .unwrap();
        provider_paused(&self.0, true);
        Err(SubmitError::Permanent("MessageRejected".into()))
    }
}

pub fn now() -> u64 {
    jkbase_mail::now_unix()
}

fn dkim() -> DkimKey {
    DkimKey {
        selector: Selector::Jk1,
        private_pkcs8_b64: "priv".into(),
        public_spki_b64: "pub".into(),
        created_unix: 1,
    }
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        })
        .unwrap();
}

/// Project `p` with a verified mail domain `host` and a mail key; approved and provisioned only
/// if `approve`. Returns the key secret.
pub fn sender(store: &Store, p: &str, t: &str, host: &str, approve: bool) -> String {
    test_support::mail_sender(store, p, t, host, approve, now())
}

/// The signing key and self-signed cert SNS bodies are "signed" with (keygen is slow: once).
struct SnsFixture {
    key: RsaPrivateKey,
    cert_pem: Vec<u8>,
}

fn sns_fixture() -> &'static SnsFixture {
    static F: OnceLock<SnsFixture> = OnceLock::new();
    F.get_or_init(|| {
        let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        let pkcs8 = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let kp =
            rcgen::KeyPair::from_pkcs8_pem_and_sign_algo(&pkcs8, &rcgen::PKCS_RSA_SHA256).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["sns.amazonaws.com".into()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(2040, 1, 1);
        let cert_pem = params.self_signed(&kp).unwrap().pem().into_bytes();
        SnsFixture { key, cert_pem }
    })
}

/// Hands out the fixture cert for the pinned URL, as SNS's host would.
struct FixtureFetcher;

#[async_trait::async_trait]
impl CertFetcher for FixtureFetcher {
    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        assert_eq!(url, CERT_URL);
        Ok(sns_fixture().cert_pem.clone())
    }
}

/// An SNS Notification carrying `message` (SES event JSON), signed as SNS signs.
pub fn sns_notification(notification_id: &str, message: &Value) -> Vec<u8> {
    sns_notification_raw(notification_id, &message.to_string())
}

/// A signed SNS notification whose `Message` is `message` verbatim (not necessarily JSON).
pub fn sns_notification_raw(notification_id: &str, message: &str) -> Vec<u8> {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let canonical = format!(
        "Message\n{message}\nMessageId\n{notification_id}\nTimestamp\n{ts}\nTopicArn\n{TOPIC}\nType\nNotification\n"
    );
    let sig = SigningKey::<Sha256>::new(sns_fixture().key.clone())
        .sign(canonical.as_bytes())
        .to_vec();
    serde_json::to_vec(&json!({
        "Type": "Notification",
        "MessageId": notification_id,
        "TopicArn": TOPIC,
        "Message": message,
        "Timestamp": ts,
        "SignatureVersion": "2",
        "Signature": base64::engine::general_purpose::STANDARD.encode(sig),
        "SigningCertURL": CERT_URL,
    }))
    .unwrap()
}

/// One edge "process": spool, policy client, backend, worker and API router. Dropping it (and
/// every clone of its spool) is a crash: the spool's files stay.
pub struct Edge {
    pub spool: Arc<Spool>,
    pub capture: Arc<CaptureBackend>,
    /// Apps' mail, and letters.
    pub worker: Worker,
    pub letters: Worker,
    pub app: Router,
    pub state: Arc<ApiState>,
    /// The SES event queue (redrive after [`MAX_RECEIVES`]) and its poller.
    pub events: Arc<MemoryQueue>,
    pub poller: Poller,
}

/// The production queue's redrive `maxReceiveCount`.
pub const MAX_RECEIVES: u32 = 5;

/// The poller's verifier: our topic, the fixture cert.
pub fn verifier() -> SnsVerifier {
    SnsVerifier::new(
        SnsConfig {
            region: REGION.into(),
            topic_arn: TOPIC.into(),
        },
        Arc::new(FixtureFetcher),
    )
    .unwrap()
}

impl Edge {
    /// Queue `body` as SNS would and run one poller pass; its queue id and what the pass did.
    pub async fn deliver_event(&self, body: Vec<u8>) -> (String, PassStats) {
        let id = self.events.push(String::from_utf8(body).unwrap());
        (id, self.poller.pass().await.unwrap())
    }
}

pub struct Harness {
    pub dir: tempfile::TempDir,
    pub store: Store,
    pub sock: PathBuf,
    pub secret: String,
    pub policy: Arc<UdsPolicyClient>,
    pub state: Arc<EdgeState>,
    server: tokio::task::JoinHandle<()>,
    attest: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
        if let Some(a) = &self.attest {
            a.abort();
        }
    }
}

impl Harness {
    pub async fn new() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        let secret = sender(&store, PROJECT, TENANT, HOST, true);
        let sock = dir.path().join("edge.sock");
        let state = Arc::new(
            EdgeState::new(store.clone(), SUFFIX, Arc::new(tokio::sync::Notify::new()))
                .with_mailto(true)
                .with_mailboxes(true),
        );
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let router = edge_router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let policy = Arc::new(UdsPolicyClient::new(&sock));
        Harness {
            dir,
            store,
            sock,
            secret,
            policy,
            state,
            server,
            attest: None,
        }
    }

    /// Serve submission attestation (the real server side) for a submission listener on `listen`,
    /// loopback standing in for the bridge: peers anywhere in `127.0.0.0/8` but `listen`'s own.
    pub fn serve_attest(&mut self, listen: std::net::SocketAddr) {
        let std::net::SocketAddr::V4(listen) = listen else {
            panic!("v4 listener")
        };
        let rules = PeerRules {
            listen,
            peers: (std::net::Ipv4Addr::new(127, 0, 0, 0), 8),
            fresh: jkbase_control::mail::peer::FRESH,
        };
        let path = attest_socket_path(&self.sock);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        self.attest = Some(tokio::spawn(serve_attest(
            listener,
            self.state.clone(),
            rules,
            |_| true,
        )));
    }

    pub fn spool_dir(&self) -> PathBuf {
        self.dir.path().join("spool")
    }

    /// Start an edge on the spool dir, with the real policy client and a fresh capture backend.
    pub async fn edge(&self) -> Edge {
        self.edge_with(self.policy.clone(), None).await
    }

    /// An edge with a chosen policy client and (optionally) backend.
    pub async fn edge_with(
        &self,
        policy: Arc<dyn PolicyClient>,
        backend: Option<Arc<dyn DeliveryBackend>>,
    ) -> Edge {
        self.edge_tuned(policy, backend, |_| {}).await
    }

    /// [`Self::edge_with`], with `tune` applied to the API state (e.g. smaller pools).
    pub async fn edge_tuned(
        &self,
        policy: Arc<dyn PolicyClient>,
        backend: Option<Arc<dyn DeliveryBackend>>,
        tune: impl FnOnce(&mut ApiState),
    ) -> Edge {
        let spool = Arc::new(Spool::open(self.spool_dir()).await.unwrap());
        let capture = Arc::new(CaptureBackend::new(self.dir.path().join("capture")).unwrap());
        let backend = backend.unwrap_or_else(|| capture.clone());
        let worker = Worker::new(spool.clone(), policy.clone(), backend.clone());
        let letters = Worker::letters(spool.clone(), policy.clone(), backend);
        let events = Arc::new(MemoryQueue::new(MAX_RECEIVES));
        let poller = Poller::new(events.clone(), Arc::new(verifier()), policy.clone());
        let mut state = ApiState::new(policy, spool.clone(), worker.wake_handle())
            .with_letters(letters.wake_handle());
        tune(&mut state);
        let state = Arc::new(state);
        Edge {
            spool,
            capture,
            worker,
            letters,
            app: api::router(state.clone()),
            state,
            events,
            poller,
        }
    }
}

/// POST `body` to `path` on `app` with an optional bearer; `(status, json body)`.
pub async fn post(
    app: &Router,
    path: &str,
    bearer: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut req = Request::post(path).header("content-type", "application/json");
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

/// Start a POST of `body` from client address `ip` (as the proxy stamps it) without waiting.
pub fn post_from(
    app: &Router,
    path: &str,
    bearer: Option<&str>,
    ip: &str,
    body: Body,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let mut req = Request::post(path)
        .header("content-type", "application/json")
        .header("x-real-ip", ip);
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let req = req.body(body).unwrap();
    let app = app.clone();
    tokio::spawn(async move {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    })
}

/// A body that records being polled and never ends.
pub fn watched_body(polled: Arc<std::sync::atomic::AtomicBool>) -> Body {
    let s = futures_util::stream::poll_fn(move |_| {
        polled.store(true, std::sync::atomic::Ordering::SeqCst);
        std::task::Poll::<Option<Result<bytes::Bytes, std::convert::Infallible>>>::Pending
    });
    Body::new(http_body_util::StreamBody::new(
        futures_util::StreamExt::map(s, |r| r.map(hyper::body::Frame::data)),
    ))
}

/// A body that sends `sent` bytes and then nothing, never ending: a slow or stalled client.
pub fn stalled_body(sent: usize) -> Body {
    use futures_util::StreamExt as _;
    let first = (sent > 0).then(|| {
        Ok::<_, std::convert::Infallible>(hyper::body::Frame::data(bytes::Bytes::from(vec![
            b' ';
            sent
        ])))
    });
    let s = futures_util::stream::iter(first).chain(futures_util::stream::pending());
    Body::new(http_body_util::StreamBody::new(s))
}

/// A JSON send from `from` to `to`.
pub fn send_body(from: &str, to: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "from": format!("Acme <{from}>"),
        "to": to,
        "subject": "Your receipt",
        "text": "Thanks for your order.",
    }))
    .unwrap()
}

/// Send through the API; the 202's `id`.
pub async fn send_ok(edge: &Edge, secret: &str, to: &[&str]) -> String {
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(secret),
        send_body("receipts@acme.example", to),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    v["id"].as_str().unwrap().to_string()
}

pub fn send_record(store: &Store, send_id: &str) -> SendRecord {
    store.get_mail_send(send_id).unwrap().expect("send record")
}

/// Today's reserved recipients for the harness project.
pub fn reserved_today(store: &Store) -> u64 {
    let o = store.get_mail_outbound(PROJECT).unwrap().unwrap();
    store
        .mail_window_counts(&o.mail_id, Stream::Transactional, now())
        .unwrap()
        .1
}
