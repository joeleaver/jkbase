//! The accept loop: admission per source address and in all, one task per session, and the
//! drain (§4(a), zero-bounce): on stop the loop stops accepting and drops its copy of the
//! listener (systemd's socket keeps the backlog for the next process), and sessions wind down by
//! the rules in [`super::framing`] — idle ones get `421` at once, ones inside DATA get the grace.

use std::io::Write as _;
use std::net::IpAddr;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::framing::Reader;
use super::session::Session;
use super::{Handler, SessionInfo, SmtpConfig, TlsSource};
use crate::api::admission::{ClientId, Pool, Refused};

/// After the drain grace, how much longer sessions get to write their `421` and close.
const DRAIN_MARGIN: Duration = Duration::from_secs(5);

/// Serve SMTP on `listener` until `stop` turns true, then drain. Returns once every session has
/// ended (or been cut off [`DRAIN_MARGIN`] after the grace).
pub async fn serve<H: Handler>(
    listener: TcpListener,
    cfg: Arc<SmtpConfig>,
    handler: Arc<H>,
    tls: Option<Arc<TlsSource>>,
    pool: Arc<Pool>,
    mut stop: watch::Receiver<bool>,
) {
    let mut sessions = JoinSet::new();
    loop {
        if *stop.borrow_and_update() {
            break;
        }
        tokio::select! {
            a = listener.accept() => match a {
                Ok((sock, addr)) => {
                    let ip = canonical(addr.ip());
                    if let Some(r) = handler.screen(ip) {
                        refuse_now(sock, &r.wire());
                        tracing::debug!(%ip, code = r.code, "smtp: connection screened out");
                        continue;
                    }
                    let ticket = match pool.enter(ClientId::from_ip(ip)) {
                        Ok(t) => t,
                        Err(why) => {
                            let msg: &[u8] = match why {
                                Refused::Client => b"421 4.7.0 too many connections from your address\r\n",
                                Refused::Full => b"421 4.3.2 too busy; try again later\r\n",
                            };
                            refuse_now(sock, msg);
                            tracing::debug!(%ip, ?why, "smtp: connection refused");
                            continue;
                        }
                    };
                    let _ = sock.set_nodelay(true);
                    let fd = if H::PEER_SOCKET { sock.as_fd().try_clone_to_owned().ok() } else { None };
                    let reader = Reader::new(Box::new(sock), stop.clone(), cfg.drain_grace);
                    let info = SessionInfo { peer: ip, helo: String::new(), tls: false, esmtp: false, authenticated: false };
                    let s = Session::new(cfg.clone(), handler.clone(), tls.clone(), reader, ticket, info, fd);
                    sessions.spawn(async move {
                        let end = s.run().await;
                        tracing::debug!(%ip, ?end, "smtp: session ended");
                    });
                }
                Err(e) => {
                    // EMFILE and friends: back off rather than spin.
                    tracing::warn!(error = %e, "smtp: accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = stop.changed() => {}
            Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
        }
    }
    drop(listener);
    let n = sessions.len();
    if n > 0 {
        tracing::info!(sessions = n, "smtp: draining");
    }
    let drained = tokio::time::timeout(cfg.drain_grace + DRAIN_MARGIN, async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!(left = sessions.len(), "smtp: drain timed out; closing");
        sessions.abort_all();
    }
}

/// Answer a connection turned away at accept and close it. Best effort and never waiting: a
/// refused flood mustn't hold tasks. tokio's `try_write` would see no readiness yet on a fresh
/// socket; the std socket's write lands in the empty send buffer at once.
fn refuse_now(sock: tokio::net::TcpStream, msg: &[u8]) {
    if let Ok(s) = sock.into_std() {
        let _ = (&s).write(msg);
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}
