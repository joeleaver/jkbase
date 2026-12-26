//! The hand-run live sandbox proof for managed mail M2 (`#[ignore]`; never in CI). One real round
//! trip through every M2 seam, with nothing faked but the tenant's own DNS host:
//!
//! approval → DNS published (Cloudflare, under a throwaway zone) → SES tenant + configuration set +
//! BYODKIM identity + MAIL FROM (`SesProvisioner`, the control IAM user) → SES verifies the domain
//! → `/v1/send` on the real edge → `SesBackend` (the send-only IAM user) → mailbox-simulator
//! delivery, bounce and complaint → SNS → the events queue → the edge's own `Poller` over
//! `SqsQueue` (the send-only IAM user again) with the real SNS signature check → the store's gate counters and suppression list → provider pause
//! and unpause → the marketing stream (`mail_live_marketing`) → teardown.
//!
//! Teardown runs whatever happened: approval is withdrawn and the provisioner deletes what it made,
//! the reconciler unpublishes, and the tenant CNAMEs are deleted. The test's own reads (identity
//! status) go through the `aws` CLI with `JKBASE_MAIL_LIVE_AWS_PROFILE`.
//!
//! ```text
//! JKBASE_MAIL_LIVE_CF_ZONE=<zone id> JKBASE_MAIL_LIVE_ZONE_NAME=<zone, never jkbase.app>
//! JKBASE_MAIL_LIVE_CF_TOKEN_FILE=<path> JKBASE_MAIL_LIVE_SES_CONTROL=<env file>
//! JKBASE_MAIL_LIVE_SES_SEND=<env file> JKBASE_MAIL_LIVE_TOPIC=<sns arn>
//! JKBASE_MAIL_LIVE_QUEUE=<sqs url> JKBASE_MAIL_LIVE_AWS_PROFILE=<profile>
//! [JKBASE_MAIL_LIVE_FIXTURE_DIR=<dir to keep the SES event JSON in>]
//! cargo test -p jkbase-server live_ses_sandbox -- --ignored --nocapture
//! ```

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use jkbase_common::mail_edge::Stream;
use jkbase_control::mail::dkim::{Selector, generate_dkim_key};
use jkbase_control::mail::edge::{EdgeState, edge_router};
use jkbase_control::mail::provision::provision_pass;
use jkbase_control::mail::reconcile::{MailSettings, run_pass};
use jkbase_control::store::*;
use jkbase_mail::api::{self, ApiState};
use jkbase_mail::backend::ses::{SesBackend, load_credentials};
use jkbase_mail::events::{PassStats, Poller, SqsQueue};
use jkbase_mail::policy::UdsPolicyClient;
use jkbase_mail::sns::{HttpsCertFetcher, SnsConfig, SnsVerifier};
use jkbase_mail::spool::Spool;
use jkbase_mail::worker::Worker;
use serde_json::{Value, json};

use crate::mail_dns_cloudflare::CloudflareDns;
use crate::mail_ses::SesProvisioner;

const REGION: &str = "ca-central-1";
pub(super) const PROJECT: &str = "m2live";
const TENANT: &str = "t-m2live";
const SIM: [&str; 3] = [
    "success@simulator.amazonses.com",
    "bounce@simulator.amazonses.com",
    "complaint@simulator.amazonses.com",
];

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} is required"))
}

pub(super) fn now() -> u64 {
    jkbase_mail::now_unix()
}

/// The test's own AWS reads: the `aws` CLI under the operator's profile (never the jkbase users).
fn aws(profile: &str, args: &[&str]) -> Result<Value> {
    let out = std::process::Command::new("aws")
        .args(args)
        .args(["--profile", profile, "--region", REGION, "--output", "json"])
        .output()
        .context("running aws")?;
    ensure!(
        out.status.success(),
        "aws {}: {}",
        args[..2].join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// Tenant-side records (the tenant's own DNS host), written straight to Cloudflare.
struct TenantDns {
    http: reqwest::Client,
    zone: String,
    token: String,
    ids: Vec<String>,
}

impl TenantDns {
    async fn cname(&mut self, name: &str, target: &str) -> Result<()> {
        let r: Value = self
            .http
            .post(format!("https://api.cloudflare.com/client/v4/zones/{}/dns_records", self.zone))
            .bearer_auth(&self.token)
            .json(&json!({"type": "CNAME", "name": name, "content": target, "ttl": 60, "proxied": false}))
            .send()
            .await?
            .json()
            .await?;
        ensure!(r["success"] == true, "CNAME {name}: {}", r["errors"]);
        self.ids
            .push(r["result"]["id"].as_str().unwrap_or_default().to_owned());
        Ok(())
    }

    async fn delete_all(&mut self) {
        for id in self.ids.drain(..) {
            let url = format!(
                "https://api.cloudflare.com/client/v4/zones/{}/dns_records/{id}",
                self.zone
            );
            if let Err(e) = self.http.delete(url).bearer_auth(&self.token).send().await {
                eprintln!("!! tenant CNAME {id} not deleted: {e}");
            }
        }
    }
}

/// Poll `f` every `every` until it returns `Some`, or fail after `limit`.
pub(super) async fn until<T, F, Fut>(
    what: &str,
    limit: Duration,
    every: Duration,
    mut f: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>>>,
{
    let start = std::time::Instant::now();
    loop {
        if let Some(v) = f().await? {
            eprintln!("-- {what}: after {}s", start.elapsed().as_secs());
            return Ok(v);
        }
        if start.elapsed() > limit {
            bail!("timed out waiting for {what}");
        }
        tokio::time::sleep(every).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_ses_sandbox_round_trip() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("warn,jkbase_control=info,jkbase_server=info")
        .with_test_writer()
        .try_init();
    let zone_name = env("JKBASE_MAIL_LIVE_ZONE_NAME")
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    assert_ne!(
        zone_name, "jkbase.app",
        "never write to the live platform zone"
    );
    let zone = env("JKBASE_MAIL_LIVE_CF_ZONE");
    let token = std::fs::read_to_string(env("JKBASE_MAIL_LIVE_CF_TOKEN_FILE"))
        .unwrap()
        .trim()
        .to_owned();
    let profile = env("JKBASE_MAIL_LIVE_AWS_PROFILE");
    let topic = env("JKBASE_MAIL_LIVE_TOPIC");

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("control.redb")).unwrap();
    // A DNS label: letters and digits only (SES rejects e.g. `_` in a domain identity).
    let tag: String = jkbase_control::auth::generate_mail_send_id()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .skip(3)
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();
    let host = format!("m2live-{tag}.{zone_name}");
    let settings = MailSettings::new(&format!("jkm-live.{zone_name}"), REGION).unwrap();
    let dns = CloudflareDns::new(token.clone(), zone.clone(), settings.guard.clone()).unwrap();
    assert_eq!(dns.verify_zone().await.unwrap(), zone_name);
    let ses = SesProvisioner::from_files(
        Path::new(&env("JKBASE_MAIL_LIVE_SES_CONTROL")),
        REGION,
        &topic,
    )
    .unwrap();
    let mut tenant_dns = TenantDns {
        http: reqwest::Client::new(),
        zone,
        token,
        ids: Vec::new(),
    };

    let result = run(
        &store,
        &settings,
        &dns,
        &ses,
        &mut tenant_dns,
        &host,
        &profile,
        &topic,
        dir.path(),
    )
    .await;

    // Teardown, whatever happened: withdraw approval, let the provisioner and reconciler remove
    // what they made, then the tenant's own records.
    eprintln!("-- teardown");
    let _ = store.delete_mail_outbound(PROJECT);
    match provision_pass(&store, &ses, false, now()).await {
        Ok(r) => eprintln!("-- provider teardown: {r:?}"),
        Err(e) => eprintln!("!! provider teardown failed: {e:#}"),
    }
    let lookup = doh();
    for _ in 0..3 {
        match run_pass(&store, Some(&dns), &lookup, &settings, now(), 100).await {
            Ok(r) if r.deleted == 0 && r.failed == 0 => break,
            Ok(r) => eprintln!("-- DNS teardown pass: {r:?}"),
            Err(e) => eprintln!("!! DNS teardown failed: {e:#}"),
        }
    }
    tenant_dns.delete_all().await;
    // jkbase's own confirm identity outlives every project by design; the proof removes it.
    let unsub = settings.guard.unsub_name();
    if let Err(e) =
        jkbase_control::mail::provision::MailProvider::delete_identity(&ses, &unsub).await
    {
        eprintln!("!! confirm identity teardown failed: {e:#}");
    }
    for rec in jkbase_control::mail::dns::DnsProvider::list_records(&dns)
        .await
        .unwrap_or_default()
    {
        if let Err(e) = jkbase_control::mail::dns::DnsProvider::delete_record(&dns, &rec.id).await {
            eprintln!("!! platform record {} teardown failed: {e:#}", rec.name);
        }
    }
    let left = jkbase_control::mail::dns::DnsProvider::list_records(&dns)
        .await
        .unwrap();
    assert!(
        left.is_empty(),
        "mail records left under the suffix: {left:?}"
    );
    let ident = aws(
        &profile,
        &["sesv2", "get-email-identity", "--email-identity", &host],
    );
    assert!(ident.is_err(), "SES identity {host} still exists");
    let ident = aws(
        &profile,
        &["sesv2", "get-email-identity", "--email-identity", &unsub],
    );
    assert!(ident.is_err(), "SES identity {unsub} still exists");
    result.unwrap();
}

fn doh() -> jkbase_control::api::DnsLookup {
    Arc::new(|name: String, rtype: &'static str| {
        Box::pin(jkbase_control::api::doh_lookup(name, rtype))
    })
}

#[allow(clippy::too_many_arguments)]
async fn run(
    store: &Store,
    settings: &MailSettings,
    dns: &CloudflareDns,
    ses: &SesProvisioner,
    tenant_dns: &mut TenantDns,
    host: &str,
    profile: &str,
    topic: &str,
    dir: &Path,
) -> Result<()> {
    // -- A project with an active custom domain, a mail domain and an approved outbound stream.
    let t0 = now();
    store.create_project(&Project {
        id: PROJECT.into(),
        name: PROJECT.into(),
        tenant_id: Some(TENANT.into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    })?;
    ensure!(store.claim_domain(&DomainRecord {
        host: host.into(),
        project_id: PROJECT.into(),
        tenant_id: TENANT.into(),
        site: None,
        kind: DomainKind::Custom,
        status: DomainStatus::Active,
        token: "tok".into(),
        created_at: t0,
        acme_delegation: None,
    })?);
    // MB2: no mail domain without the project's mail approval.
    ensure!(matches!(
        store.add_mail_domain(host, PROJECT, TENANT, t0)?,
        MailDomainAdd::NotApproved
    ));
    ensure!(store.approve_mail(PROJECT, "live proof", t0)? == ApprovalWrite::Done);
    let MailDomainAdd::Added(md) = store.add_mail_domain(host, PROJECT, TENANT, t0)? else {
        bail!("add mail domain");
    };
    for sel in Selector::ALL {
        tenant_dns
            .cname(
                &format!("{sel}._domainkey.{host}"),
                &settings.guard.dkim_name(sel, &md.dom_id),
            )
            .await?;
    }
    tenant_dns
        .cname(
            &format!("bounce.{host}"),
            &settings.guard.bounce_name(&md.dom_id),
        )
        .await?;
    ensure!(
        store.verify_mail_domain(&md, generate_dkim_key(Selector::Jk1, t0)?, t0)?
            == MailDomainWrite::Done
    );
    ensure!(
        store.request_mail_outbound(PROJECT, TENANT, "M2 live proof", t0)? == OutboundWrite::Done
    );

    // D11: mail approval alone publishes and provisions nothing of the project's; that waits for
    // outbound approval. jkbase's own
    // confirm identity is: its three records (DKIM, bounce MX + SPF) and its SES identity.
    let lookup = doh();
    let r = run_pass(store, Some(dns), &lookup, settings, now(), 100).await?;
    ensure!(r.created == 3, "published before approval: {r:?}");
    let p = provision_pass(store, ses, false, now()).await?;
    ensure!(
        p.tenants_created == 0 && p.identities_created == 1,
        "provisioned before approval: {p:?}"
    );

    store.approve_mail_outbound(PROJECT, now())?;
    let r = run_pass(store, Some(dns), &lookup, settings, now(), 100).await?;
    eprintln!("-- DNS after approval: {r:?}");
    ensure!(r.created >= 3 && r.failed == 0, "DNS publish: {r:?}");
    let p = provision_pass(store, ses, false, now()).await?;
    eprintln!("-- provider after approval: {p:?}");
    ensure!(
        // -tx and -mk, and the project's domain.
        p.failed == 0 && p.tenants_created == 2 && p.identities_created == 1,
        "provision: {p:?}"
    );

    // SES checks the BYODKIM key and the MAIL FROM MX through the tenant's CNAMEs into our zone;
    // jkbase's confirm identity, through the records under the suffix itself.
    let unsub = settings.guard.unsub_name();
    for name in [host, unsub.as_str()] {
        identity_verified(profile, name).await?;
    }
    // The confirm identity joins the -mk tenant once SES has it (a pass after verification).
    let mail_id = store
        .get_mail_outbound(PROJECT)?
        .context("outbound")?
        .mail_id;
    until(
        "the confirm identity is on the -mk tenant",
        Duration::from_secs(300),
        Duration::from_secs(10),
        || async {
            let p = provision_pass(store, ses, false, now()).await?;
            ensure!(p.failed == 0, "provision: {p:?}");
            let row = store.get_mail_provisioned(&mail_id)?;
            Ok(row
                .filter(|r| r.confirm_identity.as_deref() == Some(unsub.as_str()))
                .map(|_| ()))
        },
    )
    .await?;

    // -- The real edge: policy socket → the store's gate; SesBackend under the send-only user.
    let sock = dir.join("edge.sock");
    let edge_state = Arc::new(EdgeState::new(
        store.clone(),
        settings.guard.suffix(),
        Arc::new(tokio::sync::Notify::new()),
    ));
    let listener = tokio::net::UnixListener::bind(&sock)?;
    let server = tokio::spawn(async move { axum::serve(listener, edge_router(edge_state)).await });
    let policy = Arc::new(UdsPolicyClient::new(&sock));
    let spool = Arc::new(Spool::open(dir.join("spool")).await?);
    let backend = Arc::new(SesBackend::new(
        load_credentials(Path::new(&env("JKBASE_MAIL_LIVE_SES_SEND")))?,
        REGION,
    ));
    let recording = super::mail_live_marketing::Recording::new(backend);
    let worker = Worker::new(spool.clone(), policy.clone(), recording.clone());
    let sns = SnsVerifier::new(
        SnsConfig {
            region: REGION.into(),
            topic_arn: topic.into(),
        },
        Arc::new(HttpsCertFetcher::new()?),
    )?;
    let app = api::router(Arc::new(ApiState::new(
        policy.clone(),
        spool.clone(),
        worker.wake_handle(),
    )));
    let MailKeyCreate::Created(_, secret) = store.create_mail_key(PROJECT, TENANT, "live")? else {
        bail!("mail key");
    };
    // The production event path: the edge's own poller on the real queue, under the send-only
    // IAM user (which proves its one SQS statement is enough).
    let queue = SqsQueue::new(
        load_credentials(Path::new(&env("JKBASE_MAIL_LIVE_SES_SEND")))?,
        REGION,
        &env("JKBASE_MAIL_LIVE_QUEUE"),
    )?;
    let poller = Poller::new(Arc::new(queue), Arc::new(sns), policy.clone());
    let mut outcome = edge_round_trip(store, &app, &worker, &poller, &secret, host).await;
    if outcome.is_ok() {
        let mk = super::mail_live_marketing::marketing_round_trip(
            store,
            &app,
            &worker,
            &poller,
            policy.clone(),
            recording,
            &secret,
            host,
            &unsub,
        );
        outcome = mk.await;
    }
    server.abort();
    outcome
}

pub(super) async fn post(
    app: &axum::Router,
    path: &str,
    bearer: Option<&str>,
    body: Vec<u8>,
) -> Result<(u16, Value)> {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    let mut req = axum::http::Request::post(path).header("content-type", "application/json");
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(axum::body::Body::from(body))?)
        .await?;
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await?.to_bytes();
    Ok((
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    ))
}

async fn edge_round_trip(
    store: &Store,
    app: &axum::Router,
    worker: &Worker,
    poller: &Poller,
    secret: &str,
    host: &str,
) -> Result<()> {
    let from = format!("receipts@{host}");
    for to in SIM {
        let body = json!({"from": format!("M2 live <{from}>"), "to": [to], "subject": "jkbase M2 live proof", "text": "Simulator only."});
        let (s, v) = post(app, "/v1/send", Some(secret), serde_json::to_vec(&body)?).await?;
        ensure!(s == 202, "send to {to}: {s} {v}");
    }
    // A From outside the project's domains is refused before anything reaches SES.
    let bad = json!({"from": "x@example.com", "to": [SIM[0]], "subject": "s", "text": "t"});
    let (s, _) = post(app, "/v1/send", Some(secret), serde_json::to_vec(&bad)?).await?;
    ensure!(s == 403, "off-domain From got {s}");

    until(
        "SES accepts all three",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || async {
            worker.tick(now()).await?;
            let sends = store.list_mail_sends(PROJECT, 10, false)?;
            let failed: Vec<_> = sends
                .iter()
                .filter(|s| matches!(s.state, SendState::Failed { .. }))
                .collect();
            ensure!(failed.is_empty(), "SES refused a send: {failed:?}");
            Ok((sends.len() == 3
                && sends
                    .iter()
                    .all(|s| matches!(s.state, SendState::Submitted { .. })))
            .then_some(()))
        },
    )
    .await?;

    let mail_id = store
        .get_mail_outbound(PROJECT)?
        .context("outbound")?
        .mail_id;
    // Three `Send`, one `Delivery`, one `Bounce`, one `Complaint`, and SES's setup notice for the
    // new configuration set: every one must be applied and deleted, none deferred or poisoned.
    let mut total = PassStats::default();
    let deadline = std::time::Instant::now() + Duration::from_secs(900);
    let counts = loop {
        ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SES events; so far {total:?}"
        );
        let st = poller.pass().await?;
        if st.received > 0 {
            eprintln!("   poller pass: {st:?}");
        }
        ensure!(
            st.retried == 0 && st.poisoned == 0,
            "the poller didn't apply a real event: {st:?}"
        );
        total.received += st.received;
        total.deleted += st.deleted;
        let (c, _) = store.mail_window_counts(&mail_id, Stream::Transactional, now())?;
        if c.hard_bounces >= 1 && c.complaints >= 1 && total.deleted >= 7 {
            break c;
        }
    };
    eprintln!(
        "-- gate counters: {counts:?}; events applied and deleted: {}",
        total.deleted
    );
    ensure!(counts.sent == 3, "sent counter {counts:?}");
    let suppressed: Vec<String> = store
        .list_mail_suppressions(PROJECT)?
        .into_iter()
        .map(|s| s.address)
        .collect();
    eprintln!("-- suppressed: {suppressed:?}");
    ensure!(
        suppressed.iter().any(|a| a == SIM[1]) && suppressed.iter().any(|a| a == SIM[2]),
        "suppression {suppressed:?}"
    );
    let again = json!({"from": from, "to": [SIM[1]], "subject": "s", "text": "t"});
    let (s, _) = post(app, "/v1/send", Some(secret), serde_json::to_vec(&again)?).await?;
    ensure!(s == 403 || s == 422, "a suppressed recipient got {s}");

    // The provider-side pause (belt-and-braces with our own gate) reaches SES and lifts again.
    store.pause_mail_outbound(PROJECT, None, "live proof", now())?;
    let p = provision_pass(store, &ses_from_env()?, false, now()).await?;
    eprintln!("-- pause: {p:?}");
    ensure!(
        // Both of the project's tenants.
        p.failed == 0 && p.pause_changes == 2,
        "provider pause: {p:?}"
    );
    store.unpause_mail_outbound(PROJECT, None, now())?;
    let p = provision_pass(store, &ses_from_env()?, false, now()).await?;
    ensure!(
        p.failed == 0 && p.pause_changes == 2,
        "provider unpause: {p:?}"
    );
    Ok(())
}

/// Wait until SES reports `name` verified: DKIM, MAIL FROM, and sending.
async fn identity_verified(profile: &str, name: &str) -> Result<()> {
    until(
        &format!("SES verifies {name}"),
        Duration::from_secs(1200),
        Duration::from_secs(20),
        || async {
            let v = aws(
                profile,
                &["sesv2", "get-email-identity", "--email-identity", name],
            )?;
            let dkim = v["DkimAttributes"]["Status"].as_str().unwrap_or("");
            let from = v["MailFromAttributes"]["MailFromDomainStatus"]
                .as_str()
                .unwrap_or("");
            eprintln!(
                "   {name}: sending={} dkim={dkim} mail_from={from}",
                v["VerifiedForSendingStatus"]
            );
            ensure!(
                dkim != "FAILED" && from != "FAILED",
                "SES verification FAILED for {name}: dkim={dkim} mail_from={from}"
            );
            Ok(
                (v["VerifiedForSendingStatus"] == true && dkim == "SUCCESS" && from == "SUCCESS")
                    .then_some(()),
            )
        },
    )
    .await
}

fn ses_from_env() -> Result<SesProvisioner> {
    SesProvisioner::from_files(
        Path::new(&env("JKBASE_MAIL_LIVE_SES_CONTROL")),
        REGION,
        &env("JKBASE_MAIL_LIVE_TOPIC"),
    )
}
