//! The ports mail programs connect to (docs/managed-mailboxes-design.md §4.1–4.3): 993 (IMAP),
//! 465 and 587 (submission). The host ends TLS here and passes the plain session to the project's
//! mail VM behind a PROXY v2 header.
//!
//! The peer is anyone on the internet and the VM is assumed hostile, so for each connection, in
//! this order ([`session`]): the address and global limits ([`door`]) → TLS within a deadline, on
//! 587 after a prologue the host speaks itself ([`prologue`]) → the server name, the ONLY thing
//! that picks the project (P0-MBX-4) → not too many wrong passwords from there ([`standing`]) → a
//! slot ([`sessions`]) → the wake → the VM, and that it is still the one ([`dial`]) → bytes both
//! ways ([`relay`]). Nothing is woken for a name that isn't a
//! mailbox plane's, and no byte of IMAP, nor of SMTP after TLS, is read for its meaning.

pub(crate) mod dial;
pub(crate) mod door;
mod prologue;
pub(crate) mod proxy_v2;
mod relay;
mod session;
pub mod sessions;
pub mod standing;

use crate::{ActivityTracker, WakeError};
use anyhow::Result;
use async_trait::async_trait;
use door::Door;
use sessions::MailSessions;
use standing::Standings;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// The label under the platform's domain that all mail names hang from: `<mbx_id>.mail.<domain>`.
pub const MAIL_ZONE_LABEL: &str = "mail";

/// One of the public ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailPort {
    /// 993: IMAP, TLS from the first byte.
    Imaps,
    /// 465: submission, TLS from the first byte.
    Submissions,
    /// 587: submission, TLS after `STARTTLS`.
    Submission,
}

/// The VM a name leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailRoute {
    pub project_id: String,
    /// The mail VM's own id: sessions, activity and the wake go by it, never by the project's.
    pub vm_id: String,
}

/// What an `mbx_id` from a TLS server name is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailLookup {
    Serve(MailRoute),
    /// Known, but closed for the moment (starting, upgrading): the client is told to come back.
    TryAgain,
    /// Not a name we serve, whatever the reason. The client is told nothing.
    Unknown,
}

/// A mail VM that runs. Two answers are equal only if it is the same start of the same VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningVm {
    /// Its private address, which another VM may have had, or get.
    pub address: String,
    /// Which start of the VM this is: never the same number twice.
    pub incarnation: u64,
}

/// The control plane, as these ports see it.
#[async_trait]
pub trait MailBackend: Send + Sync {
    /// Asked for each connection, and again once the session is registered. Must be cheap: a
    /// stranger can ask with any label.
    fn find(&self, mbx_id: &str) -> MailLookup;
    /// The same for any other name, whole and normalized: a readable one of a project's mail
    /// servers, or nobody's. Asked as often.
    fn find_readable(&self, _name: &str) -> MailLookup {
        MailLookup::Unknown
    }
    /// What the TLS server name `name`, normalized, leads to. `suffix`: `.mail.<domain>`.
    fn find_name(&self, name: &str, suffix: &str) -> MailLookup {
        match name.strip_suffix(suffix) {
            Some(id) if !id.is_empty() && !id.contains('.') => self.find(id),
            Some(_) => MailLookup::Unknown,
            None => self.find_readable(name),
        }
    }
    /// Bring the mail VM up and return its private address.
    async fn wake(&self, vm_id: &str) -> Result<String, WakeError>;
    /// The mail VM if it runs now. Wakes nothing.
    async fn running(&self, vm_id: &str) -> Option<RunningVm>;
}

/// The limits at the door (§4.3) and the deadlines of a session.
#[derive(Debug, Clone)]
pub struct MailLimits {
    /// New connections a minute from one address (IPv6: one /64).
    pub new_per_minute: u32,
    /// Open connections from one address to one mail VM.
    pub open_per_address: usize,
    /// Open connections to one mail VM.
    pub open_per_vm: usize,
    /// Open connections in all, before and after TLS.
    pub open_total: usize,
    /// From accept to a finished TLS handshake, the 587 prologue included.
    pub handshake: Duration,
    /// For the VM to be awake.
    pub wake: Duration,
    /// For the VM to take the connection, and on 587 to greet.
    pub connect: Duration,
    /// Without a byte either way. Longer than the 30 minutes IMAP grants a silent client
    /// (RFC 9051 §5.4), so the mail server's own rule acts first.
    pub idle: Duration,
    /// For one side to take the next bytes. Without it a client that stops reading would keep its
    /// slot, and the VM awake, long after the VM has closed.
    pub stall: Duration,
    /// Once one side has closed: how long the other may stay silent.
    pub linger: Duration,
    /// At a server upgrade: a session silent for this long is cut, unless the client may be owed
    /// an answer (cut before the `250`, it would send its message again)...
    pub drain_quiet: Duration,
    /// ...and any other this long after the upgrade began. Also how recently before it the client
    /// must have spoken to be owed one. With the closing it must fit the server's drain grace.
    pub drain_max: Duration,
}

impl Default for MailLimits {
    fn default() -> Self {
        Self {
            new_per_minute: 60,
            open_per_address: 100,
            open_per_vm: 500,
            open_total: 8192,
            handshake: Duration::from_secs(10),
            wake: Duration::from_secs(60),
            connect: Duration::from_secs(10),
            idle: Duration::from_secs(35 * 60),
            stall: Duration::from_secs(60),
            linger: Duration::from_secs(5),
            drain_quiet: Duration::from_millis(500),
            drain_max: Duration::from_secs(3),
        }
    }
}

pub struct MailPortsConfig {
    /// The platform's domain: names are `<mbx_id>.mail.<domain>`.
    pub domain: String,
    pub imap_tls: Arc<ServerConfig>,
    pub smtp_tls: Arc<ServerConfig>,
    pub backend: Arc<dyn MailBackend>,
    /// Shared with whatever decides that a VM may sleep.
    pub sessions: Arc<MailSessions>,
    /// Who has tried too many wrong passwords. Shared with whatever hears of them from the VMs.
    pub standings: Arc<Standings>,
    pub activity: Option<ActivityTracker>,
    pub limits: MailLimits,
    pub vm_imap_port: u16,
    pub vm_submission_port: u16,
}

/// What every connection shares.
struct Shared {
    /// `.mail.<domain>`.
    name_suffix: String,
    /// What the host calls itself before TLS on 587.
    host_name: String,
    imap_tls: TlsAcceptor,
    smtp_tls: TlsAcceptor,
    backend: Arc<dyn MailBackend>,
    sessions: Arc<MailSessions>,
    standings: Arc<Standings>,
    activity: Option<ActivityTracker>,
    limits: MailLimits,
    vm_imap_port: u16,
    vm_submission_port: u16,
    door: Door,
    /// The server is being replaced: no new session, and the live ones end ([`relay`]).
    shutdown: CancellationToken,
}

/// Serve `listeners` until `shutdown`, then drain. The listening sockets are only closed here:
/// where systemd holds them, new connections wait in the backlog for the next server.
pub async fn serve(
    config: MailPortsConfig,
    listeners: Vec<(MailPort, TcpListener)>,
    shutdown: CancellationToken,
) {
    let host_name = format!("{MAIL_ZONE_LABEL}.{}", config.domain);
    let shared = Arc::new(Shared {
        name_suffix: format!(".{host_name}"),
        host_name,
        imap_tls: TlsAcceptor::from(config.imap_tls),
        smtp_tls: TlsAcceptor::from(config.smtp_tls),
        backend: config.backend,
        sessions: config.sessions,
        standings: config.standings,
        activity: config.activity,
        door: Door::new(config.limits.new_per_minute, config.limits.open_total),
        limits: config.limits,
        vm_imap_port: config.vm_imap_port,
        vm_submission_port: config.vm_submission_port,
        shutdown,
    });
    // Drain barrier: every accept loop and connection holds a sender; the last one gone, `recv`
    // returns.
    let (alive, mut all_gone) = mpsc::channel::<()>(1);
    for (port, listener) in listeners {
        tokio::spawn(accept_loop(shared.clone(), port, listener, alive.clone()));
    }
    drop(alive);
    let _ = all_gone.recv().await;
}

async fn accept_loop(
    shared: Arc<Shared>,
    port: MailPort,
    listener: TcpListener,
    alive: mpsc::Sender<()>,
) {
    info!(?port, addr = ?listener.local_addr().ok(), "mail client port listening");
    loop {
        let (stream, peer) = tokio::select! {
            biased;
            _ = shared.shutdown.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok(v) => v,
                Err(e) => {
                    // Out of descriptors, say: the same connection is offered again at once.
                    warn!(?port, error = %e, "mail client port: accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        // Before anything is spent on it.
        let Ok(place) = shared.door.enter(peer.ip(), Instant::now()) else {
            continue;
        };
        let (shared, alive) = (shared.clone(), alive.clone());
        tokio::spawn(async move {
            let _held = (alive, place);
            session::run(&shared, port, stream, peer).await;
        });
    }
}

/// Who a limit counts: an IPv4 address, or the /64 an IPv6 customer gets whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AddressKey(IpAddr);

impl From<IpAddr> for AddressKey {
    fn from(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V6(v6) => {
                let net = u128::from(v6) & !u128::from(u64::MAX);
                AddressKey(IpAddr::V6(Ipv6Addr::from(net)))
            }
            v4 => AddressKey(v4),
        }
    }
}
