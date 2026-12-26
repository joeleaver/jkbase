//! Calendars and contacts (CalDAV, CardDAV) of the managed mailboxes: `<mbx_id>.mail.<domain>` on
//! the public HTTPS port (docs/managed-mailboxes-design.md §4.5). Off unless configured, and then
//! these names lead nowhere, as any name nobody has.
//!
//! The client is anyone on the internet and the VM is assumed hostile. For each request, in this
//! order: the path, of which only calendars and contacts pass ([`target`], P0-MBX-5) → the
//! address's rate, and how many it has at once → the host name, the ONLY thing that picks the
//! project (P0-MBX-4) → a password at all, and not too many wrong ones from there ([`Standings`]) →
//! a slot, which a revocation cuts → the wake → one connection for this request alone, told who the
//! client is ([`exchange`]) → an answer with only the headers DAV needs ([`headers`]).
//!
//! The host can't check a password. So one that hasn't been let in from its address before neither
//! holds the VM awake nor wakes it more often than a few times an hour.

mod exchange;
mod headers;
mod target;

use crate::ActivityTracker;
use crate::body::{ProxyBody, full_body};
use crate::headers::ClientInfo;
use crate::mail_ports::dial::dial;
use crate::mail_ports::door::{Closed, Door};
use crate::mail_ports::sessions::MailSessions;
use crate::mail_ports::standing::Standings;
use crate::mail_ports::{AddressKey, MAIL_ZONE_LABEL, MailBackend, MailLookup, MailRoute};
use exchange::{Exchange, forgetful};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use target::{Target, target};
use tokio::time::Instant;
use tracing::debug;

/// What the VM takes for the host itself, whom it lets manage it.
const HOST_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1));

/// All that DAV has but `ACL`: nobody shares a calendar with an app password.
const METHODS: [&str; 16] = [
    "OPTIONS",
    "GET",
    "HEAD",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "COPY",
    "MOVE",
    "MKCOL",
    "MKCALENDAR",
    "PROPFIND",
    "PROPPATCH",
    "REPORT",
    "LOCK",
    "UNLOCK",
];

#[derive(Debug, Clone)]
pub struct DavLimits {
    /// Requests a minute from one address (IPv6: one /64).
    pub per_minute: u32,
    /// Requests at once from one address to one mail VM.
    pub open_per_address: usize,
    /// Requests at once to one mail VM.
    pub open_per_vm: usize,
    /// Requests at once from one address to all mail VMs together, or one with a few projects of its
    /// own could have all of `open_total`.
    pub open_per_address_total: usize,
    /// Requests at once in all.
    pub open_total: usize,
    /// Bytes in a request's body.
    pub body: u64,
    /// For the VM to be awake.
    pub wake: Duration,
    /// For the VM to take the connection.
    pub connect: Duration,
    /// Without a byte from whoever's turn it is.
    pub silence: Duration,
    /// For a request and its answer, however steadily they flow.
    pub whole: Duration,
    /// Wrong passwords from one address to one mail VM...
    pub wrong_passwords: u32,
    /// ...within this long...
    pub wrong_within: Duration,
    /// ...shut the address out for this long.
    pub wrong_shut: Duration,
    /// How often an hour those who haven't signed in may wake a VM.
    pub stranger_wakes_per_hour: u32,
    /// How long an address counts as one that has, a password revoked since or not: its wakes are
    /// then bounded by `wrong_passwords`.
    pub known_for: Duration,
}

impl Default for DavLimits {
    fn default() -> Self {
        Self {
            per_minute: 1200,
            open_per_address: 32,
            open_per_vm: 128,
            // An office behind one address meets `open_per_address` first unless it keeps eight
            // projects busy at once; and it takes sixteen such addresses to fill the total.
            open_per_address_total: 256,
            open_total: 4096,
            body: 25 * 1024 * 1024,
            wake: Duration::from_secs(60),
            connect: Duration::from_secs(10),
            silence: Duration::from_secs(60),
            whole: Duration::from_secs(600),
            wrong_passwords: 20,
            wrong_within: Duration::from_secs(600),
            wrong_shut: Duration::from_secs(900),
            stranger_wakes_per_hour: 4,
            known_for: Duration::from_secs(7 * 24 * 3600),
        }
    }
}

/// Only for a proxy that serves HTTPS: passwords come this way.
pub struct MailDavConfig {
    /// The same as the mail ports'.
    pub backend: Arc<dyn MailBackend>,
    /// The same as the mail ports': one cut ends both kinds.
    pub sessions: Arc<MailSessions>,
    /// The same as the mail ports': a wrong password counts wherever it was tried.
    pub standings: Arc<Standings>,
    pub limits: DavLimits,
    pub vm_port: u16,
}

pub(crate) struct MailDav {
    /// `.mail.<domain>`.
    name_suffix: String,
    config: MailDavConfig,
    activity: Option<ActivityTracker>,
    door: Door,
}

/// Why a request ends here.
struct Refusal {
    status: StatusCode,
    /// For the log.
    why: &'static str,
    retry_after: Option<Duration>,
}

fn refuse(status: StatusCode, why: &'static str) -> Refusal {
    Refusal {
        status,
        why,
        retry_after: None,
    }
}

fn later(status: StatusCode, why: &'static str, after: Duration) -> Refusal {
    Refusal {
        retry_after: Some(after),
        ..refuse(status, why)
    }
}

/// The client may try again shortly.
fn unavailable(why: &'static str) -> Refusal {
    later(
        StatusCode::SERVICE_UNAVAILABLE,
        why,
        Duration::from_secs(30),
    )
}

impl MailDav {
    pub(crate) fn new(
        config: MailDavConfig,
        domain: &str,
        activity: Option<ActivityTracker>,
    ) -> Self {
        Self {
            name_suffix: format!(".{MAIL_ZONE_LABEL}.{domain}"),
            activity,
            door: Door::new(config.limits.per_minute, config.limits.open_total)
                .open_per_address(config.limits.open_per_address_total),
            config,
        }
    }

    /// Whether this host is a mail name, known or not: then nobody else answers for it.
    pub(crate) fn owns(&self, hostname: &str) -> bool {
        hostname.ends_with(&self.name_suffix)
    }

    /// Answer a request for a host that is [`Self::owns`]'s. Never logs what the client sent.
    pub(crate) async fn answer(
        &self,
        hostname: &str,
        client: ClientInfo,
        req: Request<Incoming>,
    ) -> Response<ProxyBody> {
        match self.serve(hostname, client.ip, req).await {
            Ok(response) => response,
            Err(refusal) => {
                debug!(status = %refusal.status, why = refusal.why, "calendar request refused");
                refused(&refusal)
            }
        }
    }

    async fn serve(
        &self,
        hostname: &str,
        client: IpAddr,
        req: Request<Incoming>,
    ) -> Result<Response<ProxyBody>, Refusal> {
        let limits = &self.config.limits;
        let target = target(req.uri().path());
        let target = target.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "path"))?;
        // Named twice, or in the request line as well, the host could be another for the VM.
        if req.headers().get_all(header::HOST).iter().count() != 1
            || req.uri().authority().is_some()
        {
            return Err(refuse(StatusCode::BAD_REQUEST, "host"));
        }
        // An address the host itself has is no client's, and to the VM it is the host's.
        if client.to_canonical() == HOST_ADDRESS {
            return Err(refuse(StatusCode::FORBIDDEN, "the host's own address"));
        }
        let place = self.door.enter(client, Instant::now()).map_err(|closed| {
            let why = match closed {
                Closed::Rate => "rate",
                Closed::Address => "too many at once from there",
                Closed::Full => "too many at once in all",
            };
            later(StatusCode::TOO_MANY_REQUESTS, why, Duration::from_secs(60))
        })?;

        let id = hostname.strip_suffix(&self.name_suffix);
        let id = id.filter(|id| !id.is_empty() && !id.contains('.'));
        let id = id.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "not a mail name"))?;
        let route = self.find(id)?;
        if let Target::WellKnown(to) = target {
            return Ok(redirect(to));
        }
        if !METHODS.contains(&req.method().as_str()) {
            return Err(refuse(StatusCode::METHOD_NOT_ALLOWED, "method"));
        }
        if !has_password(req.headers())? {
            return Err(refuse(StatusCode::UNAUTHORIZED, "no password"));
        }
        if req.body().size_hint().lower() > limits.body {
            return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "too large"));
        }
        let head = headers::to_vm(req.headers(), hostname)
            .map_err(|status| refuse(status, "names another place"))?;

        let who = AddressKey::from(client);
        let known = self
            .config
            .standings
            .known(&route.vm_id, who, Instant::now());
        let known = known.map_err(|left| {
            later(
                StatusCode::TOO_MANY_REQUESTS,
                "too many wrong passwords",
                left,
            )
        })?;
        // As on the mail ports: the slot before the wake, so that the caps hold however many
        // arrive at once, and the name asked again once a cut reaches us.
        let slot = self.config.sessions.open_request(
            &route.vm_id,
            who,
            limits.open_per_address,
            limits.open_per_vm,
            known,
        );
        let slot = Arc::new(slot.map_err(|_| unavailable("no slot"))?);
        if self.find(id)? != route {
            return Err(unavailable("closed while connecting"));
        }

        let vm = tokio::select! {
            biased;
            _ = slot.cut.cancelled() => return Err(unavailable("cut while connecting")),
            vm = self.reach(&route, known) => vm?,
            // Whatever else the platform is busy with.
            _ = tokio::time::sleep(limits.wake + limits.connect) => {
                return Err(unavailable("the mail VM took too long"));
            }
        };
        let exchange = Exchange {
            client,
            host: hostname.to_string(),
            limits: limits.clone(),
            slot: slot.clone(),
        };
        // `OPTIONS` is answered to anyone.
        let signs_in = req.method() != Method::OPTIONS;
        let answered = async |status: StatusCode| {
            let now = Instant::now();
            if status == StatusCode::UNAUTHORIZED {
                self.config
                    .standings
                    .wrong_passwords(&route.vm_id, who, 1, now);
            } else if status.is_success() && signs_in {
                self.config.standings.signed_in(&route.vm_id, who, now);
                slot.hold();
                self.stamp(&route.vm_id).await;
            }
        };
        let held = (place, slot.clone());
        exchange
            .run(vm, req, head, answered, held)
            .await
            .map_err(|(status, why)| match status {
                StatusCode::SERVICE_UNAVAILABLE => unavailable(why),
                _ => refuse(status, why),
            })
    }

    fn find(&self, id: &str) -> Result<MailRoute, Refusal> {
        match self.config.backend.find(id) {
            MailLookup::Serve(route) => Ok(route),
            MailLookup::TryAgain => Err(unavailable("closed for now")),
            MailLookup::Unknown => Err(refuse(StatusCode::NOT_FOUND, "unknown mail name")),
        }
    }

    /// The VM awake and connected. `known`: the client has signed in from its address before.
    async fn reach(
        &self,
        route: &MailRoute,
        known: bool,
    ) -> Result<tokio::net::TcpStream, Refusal> {
        let (backend, vm_id) = (&self.config.backend, &route.vm_id);
        let limits = &self.config.limits;
        if !known
            && backend.running(vm_id).await.is_none()
            && !self
                .config
                .standings
                .stranger_may_wake(vm_id, Instant::now())
        {
            let one = 3600 / limits.stranger_wakes_per_hour.max(1);
            let after = Duration::from_secs(one.into());
            let status = StatusCode::SERVICE_UNAVAILABLE;
            return Err(later(status, "woken by strangers too often", after));
        }
        tokio::time::timeout(limits.wake, backend.wake(vm_id))
            .await
            .map_err(|_| unavailable("the mail VM took too long to wake"))?
            .map_err(|_| unavailable("the mail VM didn't wake"))?;
        let vm = tokio::time::timeout(limits.connect, dial(&**backend, vm_id, self.config.vm_port))
            .await
            .map_err(|_| unavailable("the mail VM took too long to answer"))?
            .map_err(unavailable)?;
        forgetful(&vm, limits)
            .map_err(|_| unavailable("the mail VM's connection can't be set up"))?;
        Ok(vm)
    }

    /// Activity of the mail VM, under ITS id: the project's app and database sleep on their own.
    async fn stamp(&self, vm_id: &str) {
        if let Some(activity) = &self.activity {
            let now = std::time::Instant::now();
            activity.write().await.insert(vm_id.to_string(), now);
        }
    }
}

/// Only `Basic`, which app passwords are for. Not whether it is right: the VM knows that.
fn has_password(headers: &HeaderMap) -> Result<bool, Refusal> {
    let mut given = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = given.next() else {
        return Ok(false);
    };
    if given.next().is_some() {
        return Err(refuse(StatusCode::BAD_REQUEST, "two passwords"));
    }
    let scheme = first.as_bytes().get(..6);
    Ok(scheme.is_some_and(|s| s.eq_ignore_ascii_case(b"basic ")))
}

fn redirect(to: &'static str) -> Response<ProxyBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    let headers = response.headers_mut();
    headers.insert(header::LOCATION, HeaderValue::from_static(to));
    headers::inert(headers);
    response
}

/// Says no more than the status does.
fn refused(refusal: &Refusal) -> Response<ProxyBody> {
    let status = refusal.status;
    let mut response = Response::new(full_body(status.canonical_reason().unwrap_or_default()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let text = HeaderValue::from_static("text/plain");
    headers.insert(header::CONTENT_TYPE, text);
    headers::inert(headers);
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(header::WWW_AUTHENTICATE, headers::CHALLENGE);
    }
    if status == StatusCode::METHOD_NOT_ALLOWED
        && let Ok(allowed) = HeaderValue::from_str(&METHODS.join(", "))
    {
        headers.insert(header::ALLOW, allowed);
    }
    if let Some(after) = refusal.retry_after {
        let seconds = after.as_secs().max(1);
        headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    response
}
