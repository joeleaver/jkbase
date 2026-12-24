//! One client connection, from accept to its end.

use super::sessions::MailSession;
use super::{MailLookup, MailPort, MailRoute, Shared, prologue, proxy_v2, relay};
use jkbase_common::routing::normalize_host;
use jkbase_wsproxy::set_relay_keepalive;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::ProtocolVersion;
use tokio_rustls::server::TlsStream;
use tracing::debug;

/// Between attempts at a VM whose mail server isn't listening yet.
const CONNECT_RETRY: Duration = Duration::from_millis(100);
/// For telling a client to come back later.
const GOODBYE: Duration = Duration::from_secs(2);

/// Never logs what the client sent, its server name included.
pub(super) async fn run(shared: &Shared, port: MailPort, stream: TcpStream, peer: SocketAddr) {
    match serve(shared, port, stream, peer).await {
        Ok(end) => debug!(?port, ?end, "mail session ended"),
        Err(reason) => debug!(?port, reason, "mail connection dropped"),
    }
}

async fn serve(
    shared: &Shared,
    port: MailPort,
    stream: TcpStream,
    peer: SocketAddr,
) -> Result<relay::End, &'static str> {
    let server = stream.local_addr().map_err(|_| "gone")?;
    let _ = stream.set_nodelay(true);
    let _ = set_relay_keepalive(&stream);

    let mut client = tokio::select! {
        biased;
        _ = shared.shutdown.cancelled() => return Err("draining"),
        r = tokio::time::timeout(shared.limits.handshake, secure(shared, port, stream)) => {
            r.map_err(|_| "no TLS within the deadline")??
        }
    };

    // The server name alone picks the project (P0-MBX-4).
    let mbx_id = {
        let name = client.get_ref().1.server_name().ok_or("no server name")?;
        let name = normalize_host(name);
        let id = name.strip_suffix(&shared.name_suffix);
        id.filter(|id| !id.is_empty() && !id.contains('.'))
            .ok_or("not a mail name")?
            .to_string()
    };
    let route = match shared.backend.find(&mbx_id) {
        MailLookup::Serve(route) => route,
        MailLookup::TryAgain => return come_back_later(port, client, "closed for now").await,
        MailLookup::Unknown => return Err("unknown mail name"),
    };

    // The slot before the wake, so that the caps hold however many arrive at once and the VM can't
    // be put to sleep from here on.
    let limits = &shared.limits;
    let slot = match shared.sessions.open(
        &route.vm_id,
        peer.ip().into(),
        limits.open_per_address,
        limits.open_per_vm,
    ) {
        Ok(slot) => slot,
        Err(_) => return come_back_later(port, client, "no slot").await,
    };
    // Asked again now that a cut reaches us: one made between the first answer and the slot missed
    // this session, but whatever it was made for shows here.
    match shared.backend.find(&mbx_id) {
        MailLookup::Serve(now) if now == route => {}
        MailLookup::TryAgain => return come_back_later(port, client, "closed for now").await,
        _ => return Err("closed while connecting"),
    }

    let reached = tokio::select! {
        biased;
        _ = slot.cut.cancelled() => return Err("cut while connecting"),
        _ = shared.shutdown.cancelled() => return Err("draining"),
        r = reach(shared, port, &route, header(&client, peer, server)) => r,
    };
    let vm = match reached {
        Ok(vm) => vm,
        Err(reason) => return come_back_later(port, client, reason).await,
    };

    let end = splice(shared, &route, &slot, &mut client, vm).await;
    // The idle clock of the VM starts at the end of the session, not at its last byte.
    stamp(shared, &route.vm_id).await;
    Ok(end)
}

/// To a finished TLS handshake, on 587 through the lines before it.
async fn secure(
    shared: &Shared,
    port: MailPort,
    mut stream: TcpStream,
) -> Result<TlsStream<TcpStream>, &'static str> {
    let acceptor = match port {
        MailPort::Imaps => &shared.imap_tls,
        MailPort::Submissions => &shared.smtp_tls,
        MailPort::Submission => {
            prologue::until_starttls(&mut stream, &shared.host_name).await?;
            &shared.smtp_tls
        }
    };
    acceptor.accept(stream).await.map_err(|_| "TLS handshake")
}

fn header(client: &TlsStream<TcpStream>, peer: SocketAddr, server: SocketAddr) -> Vec<u8> {
    let tls = client.get_ref().1;
    let version = match tls.protocol_version() {
        Some(ProtocolVersion::TLSv1_3) => "TLSv1.3",
        Some(ProtocolVersion::TLSv1_2) => "TLSv1.2",
        _ => "unknown",
    };
    let cipher = tls
        .negotiated_cipher_suite()
        .map_or("unknown".into(), |c| format!("{:?}", c.suite()));
    proxy_v2::header(peer, server, (version, &cipher))
}

/// The VM awake, connected, told who the client is, and on 587 past its greeting.
async fn reach(
    shared: &Shared,
    port: MailPort,
    route: &MailRoute,
    header: Vec<u8>,
) -> Result<TcpStream, &'static str> {
    let ip = tokio::time::timeout(shared.limits.wake, shared.backend.wake(&route.vm_id))
        .await
        .map_err(|_| "the mail VM took too long to wake")?
        .map_err(|e| {
            debug!(vm = %route.vm_id, error = ?e, "mail VM not woken");
            "the mail VM didn't wake"
        })?;
    stamp(shared, &route.vm_id).await;
    let vm_port = match port {
        MailPort::Imaps => shared.vm_imap_port,
        MailPort::Submissions | MailPort::Submission => shared.vm_submission_port,
    };
    tokio::time::timeout(shared.limits.connect, async {
        let mut vm = loop {
            match TcpStream::connect((ip.as_str(), vm_port)).await {
                Ok(vm) => break vm,
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    tokio::time::sleep(CONNECT_RETRY).await;
                }
                Err(_) => return Err("the mail VM can't be reached"),
            }
        };
        let _ = vm.set_nodelay(true);
        let _ = set_relay_keepalive(&vm);
        vm.write_all(&header)
            .await
            .map_err(|_| "the mail VM closed")?;
        if port == MailPort::Submission {
            prologue::drop_greeting(&mut vm).await?;
        }
        Ok(vm)
    })
    .await
    .map_err(|_| "the mail VM took too long to answer")?
}

async fn splice(
    shared: &Shared,
    route: &MailRoute,
    slot: &MailSession,
    client: &mut TlsStream<TcpStream>,
    vm: TcpStream,
) -> relay::End {
    let stamp = || stamp(shared, &route.vm_id);
    relay::relay(
        client,
        vm,
        &shared.limits,
        &slot.cut,
        &shared.shutdown,
        stamp,
    )
    .await
}

/// Activity of the mail VM, under ITS id: the project's app and database sleep on their own.
async fn stamp(shared: &Shared, vm_id: &str) {
    if let Some(activity) = &shared.activity {
        let mut activity = activity.write().await;
        activity.insert(vm_id.to_string(), Instant::now());
    }
}

/// The name was right but there is no session to be had now: say so in the protocol, or a mail
/// program shows its user a broken account.
async fn come_back_later(
    port: MailPort,
    mut client: TlsStream<TcpStream>,
    reason: &'static str,
) -> Result<relay::End, &'static str> {
    let text: &[u8] = match port {
        MailPort::Imaps => b"* BYE [UNAVAILABLE] Try again later\r\n",
        MailPort::Submissions | MailPort::Submission => b"421 4.3.2 Try again later\r\n",
    };
    let _ = tokio::time::timeout(GOODBYE, async {
        client.write_all(text).await?;
        client.shutdown().await?;
        // What the client has sent meanwhile (its `EHLO`, on 587) is read, or closing would reset
        // the connection and could take the answer with it.
        while client.read(&mut [0; 1024]).await? > 0 {}
        std::io::Result::Ok(())
    })
    .await;
    Err(reason)
}
