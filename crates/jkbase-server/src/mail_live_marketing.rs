//! The marketing half (M2b) of the hand-run live sandbox proof in `mail_live_tests`: a marketing
//! send through the real edge to the SES mailbox simulator on the project's own `-mk` tenant,
//! carrying jkbase's `List-Unsubscribe` (the bytes SES was handed are kept and checked); the
//! one-click unsubscribe on the recipient's pages and the gate that then refuses; the PoW
//! re-subscribe form; the confirmation sent from `confirm@unsub.<suffix>` on that same `-mk`
//! tenant; its link lifting the list; and the provider's events landing per stream, with the
//! confirmation's own events on no tenant surface.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use jkbase_common::mail_edge::Stream;
use jkbase_control::store::*;
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::events::Poller;
use jkbase_mail::marketing::MarketingClient;
use jkbase_mail::marketing::confirm::ConfirmWorker;
use jkbase_mail::marketing::pages::{self, PagesState};
use jkbase_mail::marketing::pow::{PowGate, solve};
use jkbase_mail::policy::UdsPolicyClient;
use jkbase_mail::worker::Worker;
use serde_json::json;
use tower::ServiceExt as _;

use super::mail_live_tests::{PROJECT, now, post, until};

/// One message as it was handed to the provider.
#[derive(Clone)]
pub(super) struct Handed {
    pub tenant: String,
    pub configuration_set: String,
    pub from: String,
    pub raw: Vec<u8>,
}

/// The real backend, keeping a copy of every message it accepted.
pub(super) struct Recording {
    inner: Arc<dyn DeliveryBackend>,
    pub handed: Mutex<Vec<Handed>>,
}

impl Recording {
    pub fn new(inner: Arc<dyn DeliveryBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            handed: Mutex::new(Vec::new()),
        })
    }

    fn last(&self) -> Option<Handed> {
        self.handed.lock().unwrap().last().cloned()
    }
}

#[async_trait]
impl DeliveryBackend for Recording {
    async fn submit(&self, msg: &Submission<'_>) -> Result<String, SubmitError> {
        let id = self.inner.submit(msg).await?;
        self.handed.lock().unwrap().push(Handed {
            tenant: msg.provider_tenant.to_string(),
            configuration_set: msg.configuration_set.to_string(),
            from: msg.from.to_string(),
            raw: msg.raw.to_vec(),
        });
        Ok(id)
    }
}

const RCPT: &str = "success@simulator.amazonses.com";

fn after<'a>(s: &'a str, a: &str, end: &[char]) -> Result<&'a str> {
    let i = s.find(a).with_context(|| format!("{a} not in message"))? + a.len();
    let n = s[i..].find(end).unwrap_or(s.len() - i);
    Ok(&s[i..i + n])
}

async fn page(app: &Router, method: &str, path: &str, form: Option<&str>) -> Result<(u16, String)> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("x-real-ip", "203.0.113.9");
    if form.is_some() {
        req = req.header("content-type", "application/x-www-form-urlencoded");
    }
    let body = form.map_or_else(Body::empty, |f| Body::from(f.to_string()));
    let resp = app.clone().oneshot(req.body(body)?).await?;
    let s = resp.status().as_u16();
    let b = resp.into_body().collect().await?.to_bytes();
    Ok((s, String::from_utf8_lossy(&b).into_owned()))
}

async fn send(app: &Router, secret: &str, from: &str, list: &str) -> Result<u16> {
    let body = json!({
        "from": format!("M2b live <{from}>"), "to": [RCPT],
        "subject": "jkbase M2b live proof", "text": "Simulator only.",
        "stream": "marketing", "list": list,
    });
    Ok(
        post(app, "/v1/send", Some(secret), serde_json::to_vec(&body)?)
            .await?
            .0,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn marketing_round_trip(
    store: &Store,
    app: &Router,
    worker: &Worker,
    poller: &Poller,
    policy: Arc<UdsPolicyClient>,
    recording: Arc<Recording>,
    secret: &str,
    host: &str,
    confirm_domain: &str,
) -> Result<()> {
    let o = store.get_mail_outbound(PROJECT)?.context("outbound")?;
    let mk_tenant = o.provider_tenant(Stream::Marketing);
    let from = format!("news@{host}");

    // -- A marketing send: jkbase's unsubscribe headers, on the -mk tenant, accepted by SES.
    ensure!(
        send(app, secret, &from, "news").await? == 202,
        "marketing send"
    );
    until(
        "SES accepts the marketing send",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || async {
            worker.tick(now()).await?;
            Ok(recording
                .last()
                .filter(|h| h.tenant == mk_tenant)
                .map(|_| ()))
        },
    )
    .await?;
    let sent = recording.last().context("handed")?;
    ensure!(
        sent.configuration_set == mk_tenant,
        "config set {}",
        sent.configuration_set
    );
    let raw = String::from_utf8_lossy(&sent.raw).into_owned();
    let lu = after(&raw, "List-Unsubscribe: ", &['\r'])?.to_string();
    eprintln!("-- List-Unsubscribe handed to SES: {lu}");
    ensure!(
        raw.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"),
        "one-click header missing"
    );
    let token = after(&raw, "/u/", &['>'])?.to_string();
    // No inbound MX runs yet (M4), so the one-click HTTPS link is the only unsubscribe named.
    ensure!(!lu.contains("mailto:"), "a mailto nobody receives: {lu}");

    // -- One click on the recipient's page; the gate then refuses the list.
    let client: Arc<dyn MarketingClient> = policy;
    let (st, mut resubs) = PagesState::with(client.clone(), PowGate::with_bits(14, 18), now);
    let pages = pages::router(st);
    let (s, _) = page(&pages, "GET", &format!("/u/{token}"), None).await?;
    ensure!(s == 200, "unsubscribe page {s}");
    let (s, _) = page(
        &pages,
        "POST",
        &format!("/u/{token}"),
        Some("List-Unsubscribe=One-Click"),
    )
    .await?;
    ensure!(s == 200, "one-click POST {s}");
    ensure!(
        send(app, secret, &from, "news").await? == 422,
        "an unsubscribed list still sent"
    );

    // -- Re-subscribe: the PoW form, the confirmation on the project's own -mk tenant.
    let (s, form) = page(&pages, "GET", &format!("/r/{PROJECT}"), None).await?;
    ensure!(s == 200, "form {s}");
    let ch = after(&form, "name=\"challenge\" value=\"", &['"'])?.to_string();
    let c = solve(&ch, RCPT).context("solve")?;
    let body = format!(
        "address={}&challenge={ch}&counter={c}",
        RCPT.replace('@', "%40")
    );
    let (s, _) = page(&pages, "POST", &format!("/r/{PROJECT}"), Some(&body)).await?;
    ensure!(s == 200, "resubscribe POST {s}");
    while let Ok(r) = resubs.try_recv() {
        client.resubscribe_request(&r).await?;
    }
    let confirms = ConfirmWorker::new(client.clone(), recording.clone());
    ensure!(confirms.tick(now()).await? == 1, "one confirmation due");
    let conf = recording.last().context("confirmation")?;
    ensure!(conf.tenant == mk_tenant, "confirmation on {}", conf.tenant);
    ensure!(
        conf.from == format!("confirm@{confirm_domain}"),
        "from {}",
        conf.from
    );
    let craw = String::from_utf8_lossy(&conf.raw).into_owned();
    ensure!(
        !craw.contains("List-Unsubscribe"),
        "a confirmation carries no unsubscribe"
    );
    let ctoken = after(&craw, "/c/", &['\r', '\n'])?.to_string();
    eprintln!(
        "-- confirmation accepted by SES from {} on {}",
        conf.from, conf.tenant
    );
    let (s, view) = page(&pages, "GET", &format!("/c/{ctoken}"), None).await?;
    ensure!(s == 200 && view.contains("list:news"), "confirm page {s}");
    let (s, _) = page(
        &pages,
        "POST",
        &format!("/c/{ctoken}"),
        Some("lift=list%3Anews"),
    )
    .await?;
    ensure!(s == 200, "confirm POST {s}");
    ensure!(
        send(app, secret, &from, "news").await? == 202,
        "re-subscribed list refused"
    );
    worker.tick(now()).await?;

    // -- Events per stream: the marketing sends' deliveries reach the tenant; the
    // confirmation's don't (it counts only in the project's marketing gate).
    until(
        "marketing deliveries applied",
        Duration::from_secs(900),
        Duration::from_secs(1),
        || async {
            let st = poller.pass().await?;
            ensure!(st.retried == 0 && st.poisoned == 0, "poller: {st:?}");
            let ev = store.list_tenant_mail_events(&o.mail_id, 0, 100)?;
            let delivered = ev
                .iter()
                .filter(|e| e.kind == TenantEventKind::Delivered && e.stream == Stream::Marketing)
                .count();
            let (c, _) = store.mail_window_counts(&o.mail_id, Stream::Marketing, now())?;
            Ok((delivered >= 2 && c.sent >= 2).then_some((ev, c)))
        },
    )
    .await
    .map(|(ev, c)| {
        eprintln!("-- marketing gate: {c:?}; tenant events: {}", ev.len());
        for e in &ev {
            eprintln!(
                "   {:?} {:?} {} list={:?}",
                e.kind, e.stream, e.address, e.list
            );
        }
    })?;
    let ev = store.list_tenant_mail_events(&o.mail_id, 0, 100)?;
    let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
    ensure!(kinds.contains(&TenantEventKind::Unsubscribed), "{kinds:?}");
    ensure!(kinds.contains(&TenantEventKind::Resubscribed), "{kinds:?}");
    let mk_delivered = ev
        .iter()
        .filter(|e| e.kind == TenantEventKind::Delivered && e.stream == Stream::Marketing)
        .count();
    ensure!(
        mk_delivered == 2,
        "only the two marketing deliveries (the confirmation's is not the tenant's): {kinds:?}"
    );
    let logged = store
        .list_mail_sends(PROJECT, 100, false)?
        .into_iter()
        .filter(|s| s.stream == Stream::Marketing)
        .count();
    ensure!(
        logged == 2,
        "the log shows the two marketing sends, never the confirmation: {logged}"
    );
    Ok(())
}
