//! The accept loop. hyper's HTTP/1 server with a short header-read deadline and a cap on open
//! connections; body deadlines and minimum rate are [`super::body`]'s. Only HTTP/1.1: the proxy in
//! front speaks nothing else to loopback.
//!
//! Every connection is the proxy's (loopback only), and the proxy opens one per request after it
//! has read the client's whole head on its own slow-loris timer, then writes ours at once. So a
//! connection here serves exactly one request (no idle keep-alive to hold a slot), and a head that
//! takes more than [`HEADER_READ_TIMEOUT`] isn't the proxy's.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// A request head must arrive within this.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections served at once; past this, accepts wait. Sending tenants can hold at most a
/// quarter ([`super::SEND_REQUESTS`]); the rest are for requests whose key isn't known yet, which
/// each hold a slot for at most a lookup's wait (see the [`super`] module's arithmetic).
pub const MAX_CONNECTIONS: usize = 4096;
/// hyper's read buffer per connection (its default is ~400 KiB). A body chunk is in this buffer
/// before the handler can reserve it, so this bounds what a connection costs outside the pools:
/// 4096 × 32 KiB = 128 MiB. It also caps a request head, which here is a few hundred bytes, and
/// a body chunk (a 15 MiB body is ~480 reads).
pub const CONN_BUF_BYTES: usize = 32 * 1024;

/// Serve `app` on `listener` until the task is dropped.
pub async fn serve(listener: TcpListener, app: Router) -> std::io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = slots.clone().acquire_owned().await.expect("semaphore open");
        let (stream, _peer) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                // EMFILE and friends: back off rather than spin.
                tracing::warn!(error = %e, "mail api accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let svc = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .keep_alive(false)
                .max_buf_size(CONN_BUF_BYTES)
                .serve_connection(TokioIo::new(stream), svc);
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "mail api connection ended");
            }
        });
    }
}
