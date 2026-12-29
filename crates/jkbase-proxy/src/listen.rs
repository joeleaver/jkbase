//! The listeners: plain HTTP, HTTPS (with the managed-DB ALPN demux), the HTTP→HTTPS redirect,
//! and the per-connection drive that makes the zero-bounce drain converge.

use crate::accept::AcceptErrors;
use crate::edge::VisitorStream;
use crate::headers::ClientInfo;
use crate::{SharedState, db_preamble, proxy_request, tls};
use anyhow::Result;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

/// Resolve the listener: the inherited (socket-activated) one if present, else bind `0.0.0.0:port`
/// — the exact historical `bind(([0,0,0,0],port))` semantics for the local-dev / non-activated path.
pub(crate) async fn resolve_listener(
    inherited: Option<TcpListener>,
    port: u16,
) -> Result<TcpListener> {
    match inherited {
        Some(l) => Ok(l),
        None => Ok(TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?),
    }
}

pub(crate) async fn serve_http(
    inherited: Option<TcpListener>,
    port: u16,
    shared: Arc<SharedState>,
    shutdown: CancellationToken,
    conn_tx: mpsc::Sender<()>,
) -> Result<()> {
    let listener = resolve_listener(inherited, port).await?;
    info!(addr = %listener.local_addr()?, domain = %shared.domain, "HTTP proxy listening");

    let mut errors = AcceptErrors::new("HTTP");
    loop {
        let (stream, peer) = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break, // stop accepting → leave the socket for the successor
            accept = listener.accept() => match accept {
                Ok(v) => v,
                Err(e) => { errors.failed(&e).await; continue; }
            },
        };
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        let permit = conn_tx.clone(); // held for the task's life = drain-barrier membership
        tokio::spawn(async move {
            let _permit = permit;
            let (stream, visitor) = VisitorStream::new(stream, shared.static_edge.as_ref());
            let io = TokioIo::new(stream);
            let client = ClientInfo {
                ip: peer.ip(),
                proto: "http",
            };
            let svc = service_fn(move |mut req| {
                if let Some(visitor) = &visitor {
                    req.extensions_mut().insert(visitor.clone());
                }
                proxy_request(shared.clone(), client, req)
            });
            // with_upgrades(): keep driving the connection after a 101 so a proxied WebSocket can
            // reclaim the raw stream. header_read_timeout caps slow-header (slowloris) connections.
            let conn = http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .serve_connection(io, svc)
                .with_upgrades();
            drive_connection(conn, shutdown, "proxy connection error").await;
        });
    }
    Ok(()) // listener dropped → our DUP closes; systemd's original stays listening
}

pub(crate) async fn serve_https(
    inherited: Option<TcpListener>,
    port: u16,
    acceptor: TlsAcceptor,
    shared: Arc<SharedState>,
    shutdown: CancellationToken,
    conn_tx: mpsc::Sender<()>,
) -> Result<()> {
    let listener = resolve_listener(inherited, port).await?;
    info!(addr = %listener.local_addr()?, domain = %shared.domain, "HTTPS proxy listening");

    let mut errors = AcceptErrors::new("HTTPS");
    loop {
        let (stream, peer) = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            accept = listener.accept() => match accept {
                Ok(v) => v,
                Err(e) => { errors.failed(&e).await; continue; }
            },
        };
        let acceptor = acceptor.clone();
        let shared = shared.clone();
        let shutdown = shutdown.clone();
        let permit = conn_tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let (stream, visitor) = VisitorStream::new(stream, shared.static_edge.as_ref());
            let tls_stream = match acceptor.accept(stream).await {
                Ok(s) => s,
                Err(e) => {
                    error!(error = %e, "TLS handshake failed");
                    return;
                }
            };
            // ALPN demux (D3): a connection that negotiated `jkbase-db` is the managed-DB
            // reach plane — route it to the DB ingress and NEVER into the HTTP host-router,
            // so a `.db.*` host can't be woken by an unauthenticated HTTP request ([R6]/[R7]).
            // A db-ALPN connection with the ingress unconfigured is dropped. This task holds
            // `_permit` (drain-barrier membership) for the relay's whole life; the drain
            // deadline force-closes it via the registry (see `serve`).
            if tls_stream.get_ref().1.alpn_protocol() == Some(db_preamble::DB_ALPN) {
                if let Some(ingress) = shared.db_ingress.clone() {
                    ingress.handle(tls_stream, peer.ip()).await;
                }
                return;
            }
            let io = TokioIo::new(tls_stream);
            let client = ClientInfo {
                ip: peer.ip(),
                proto: "https",
            };
            let svc = service_fn(move |mut req| {
                if let Some(visitor) = &visitor {
                    req.extensions_mut().insert(visitor.clone());
                }
                proxy_request(shared.clone(), client, req)
            });
            let conn = http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .serve_connection(io, svc)
                .with_upgrades();
            drive_connection(conn, shutdown, "HTTPS connection error").await;
        });
    }
    Ok(())
}

/// Drive one upgradeable hyper connection to completion, and on `shutdown` GRACEFULLY shut it down
/// (finish the in-flight response, send `Connection: close`, stop reading new requests) so the
/// drain barrier converges — `graceful_shutdown()` is what turns an idle keep-alive (whose later
/// reads are untimed) from "hangs until the client leaves" into "ends promptly". A WebSocket relay
/// has already handed off the raw stream at `101`, so this returns promptly and never pins the
/// drain on a long-lived splice.
pub(crate) async fn drive_connection<I, S>(
    conn: hyper::server::conn::http1::UpgradeableConnection<I, S>,
    shutdown: CancellationToken,
    err_msg: &'static str,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: hyper::service::HttpService<hyper::body::Incoming> + Send + 'static,
    S::Future: Send,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    S::ResBody: Send + 'static,
    <S::ResBody as hyper::body::Body>::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    <S::ResBody as hyper::body::Body>::Data: Send,
{
    tokio::pin!(conn);
    tokio::select! {
        res = conn.as_mut() => { if let Err(e) = res { error!(error = %e, "{err_msg}"); } }
        _ = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            if let Err(e) = conn.await { error!(error = %e, "{err_msg}"); }
        }
    }
}

pub(crate) async fn serve_http_redirect(
    inherited: Option<TcpListener>,
    port: u16,
    domain: Arc<String>,
    cert_manager: Arc<tls::CertManager>,
    shutdown: CancellationToken,
) -> Result<()> {
    const ACME_PREFIX: &str = "/.well-known/acme-challenge/";
    let listener = resolve_listener(inherited, port).await?;
    info!(addr = %listener.local_addr()?, "HTTP->HTTPS redirect listening (with ACME HTTP-01)");

    let mut errors = AcceptErrors::new("HTTP redirect");
    loop {
        let (stream, _peer) = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break, // stop accepting; 301/ACME conns are instant, no per-conn drain
            accept = listener.accept() => match accept {
                Ok(v) => v,
                Err(e) => { errors.failed(&e).await; continue; }
            },
        };
        let domain = domain.clone();
        let cm = cert_manager.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                let domain = domain.clone();
                let cm = cm.clone();
                async move {
                    let path = req.uri().path().to_string();
                    // Answer ACME HTTP-01 challenges instead of redirecting them.
                    if let Some(token) = path.strip_prefix(ACME_PREFIX) {
                        return Ok::<_, hyper::Error>(match cm.challenge_response(token).await {
                            Some(body) => Response::builder()
                                .status(StatusCode::OK)
                                .header("Content-Type", "text/plain")
                                .body(Full::new(Bytes::from(body)))
                                .unwrap(),
                            None => Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                        });
                    }
                    let host = req
                        .headers()
                        .get("host")
                        .and_then(|h| h.to_str().ok())
                        .unwrap_or(&domain)
                        .to_string();
                    let pq = req
                        .uri()
                        .path_and_query()
                        .map(|pq| pq.as_str())
                        .unwrap_or("/");
                    let location = format!("https://{host}{pq}");
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::MOVED_PERMANENTLY)
                            .header("Location", location)
                            .body(Full::new(Bytes::new()))
                            .unwrap(),
                    )
                }
            });
            if let Err(e) = http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .serve_connection(io, svc)
                .await
            {
                error!(error = %e, "redirect connection error");
            }
        });
    }
    Ok(())
}
