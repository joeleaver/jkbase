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
/// quarter ([`super::SEND_REQUESTS`]) and the recipient pages' form reads half (a quarter per page
/// family); the rest are for requests whose key isn't known yet, which each hold a slot for at
/// most a lookup's wait, and pages waiting on the server (see the [`super`] module's arithmetic).
pub const MAX_CONNECTIONS: usize = 4096;
/// hyper's read buffer per connection (its default is ~400 KiB). A body chunk is in this buffer
/// before the handler can reserve it, so this bounds what a connection costs outside the pools:
/// 4096 × 32 KiB = 128 MiB. It also caps a request head, which here is a few hundred bytes, and
/// a body chunk (a 15 MiB body is ~480 reads).
pub const CONN_BUF_BYTES: usize = 32 * 1024;
/// Files the edge needs open beyond its connections: spool bodies being written or sent, the
/// spool's database, the server's Unix socket, SES/SQS/cert-host connections.
pub const FD_HEADROOM: u64 = 1024;
/// The soft open-file limit the edge refuses to start below: every connection slot is a socket,
/// and running out turns into EMFILE on spool files, the server socket and SQS, which fails every
/// tenant at once. The unit sets `LimitNOFILE` well above it.
pub const MIN_OPEN_FILES: u64 = MAX_CONNECTIONS as u64 + FD_HEADROOM;

/// Refuse to run with a soft open-file limit below [`MIN_OPEN_FILES`] (systemd's default soft
/// limit is 1024, and Rust doesn't raise it).
pub fn check_open_files() -> anyhow::Result<u64> {
    check_open_files_for(0)
}

/// [`check_open_files`] with `extra` more sockets to come (the MX's connection slots).
pub fn check_open_files_for(extra: u64) -> anyhow::Result<u64> {
    let need = MIN_OPEN_FILES + extra;
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one `rlimit` through a valid pointer.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        anyhow::bail!(
            "getrlimit(RLIMIT_NOFILE): {}",
            std::io::Error::last_os_error()
        );
    }
    let cur = lim.rlim_cur;
    if cur < need {
        anyhow::bail!(
            "open-file limit is {cur}, below the {need} the edge's connection slots \
             need: set LimitNOFILE (the unit sets 16384)"
        );
    }
    Ok(cur)
}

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
