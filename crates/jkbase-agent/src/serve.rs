//! The agent's :80 accept loop.
//!
//! The agent is PID 1: if `main` returns, the guest kernel panics ("Attempted to kill init") and
//! the VM is gone. The loop used to end on the first `accept` error with `?` — and `accept` fails
//! transiently by design: EMFILE/ENFILE when connections outrun the fd limit, ENOBUFS/ENOMEM under
//! memory pressure, ECONNABORTED for a peer that reset while queued. On-box, a burst of aborted
//! connections drove the fd count to the limit and the next `accept` took the whole VM down
//! (`agent_keeps_accepting_under_a_console_log_flood`). Now no accept error is fatal: it is
//! logged (rate-limited — the log is the console) and the loop pauses briefly so connections
//! already open can finish and free their fds, then carries on.

use crate::AgentState;
use crate::http::handle_request;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tracing::{debug, warn};

/// Pause after a failed `accept`, so an fd/memory shortage isn't a hot loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// At most one accept-error line per this interval (with a count of those suppressed).
const ACCEPT_LOG_EVERY: Duration = Duration::from_secs(10);

/// Accept and serve connections until the process ends. Never returns.
pub(crate) async fn accept_forever(listener: TcpListener, state: Arc<AgentState>) -> ! {
    let mut errors = ErrorLog::default();
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _peer)) => stream,
            Err(e) => {
                errors.record(&e, Instant::now());
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        // Which interface accepted this connection: the host reaches the agent over the VM's
        // eth0 (dest = guest_ip), the in-VM tenant app over loopback. Used to fence
        // `/_jkbase/*` control endpoints off guest loopback ([R3]). Unknown ⇒ not-loopback
        // (allow) so a local_addr glitch can't break host health checks — the /_jkbase/db
        // splice secret is the real gate regardless.
        let on_loopback = stream
            .local_addr()
            .map(|a| a.ip().is_loopback())
            .unwrap_or(false);
        let state = state.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req| handle_request(state.clone(), req, on_loopback));
            // with_upgrades(): required to proxy WebSockets through to the container.
            if let Err(e) = http1::Builder::new()
                .serve_connection(io, svc)
                .with_upgrades()
                .await
            {
                // A client that hangs up mid-request (the host proxy's timeout, a health probe
                // giving up) is routine, and arrives in bursts: not worth a console line each.
                if e.is_incomplete_message() {
                    debug!(error = %e, "client closed the connection mid-request");
                } else {
                    warn!(error = %e, "connection error");
                }
            }
        });
    }
}

/// Rate limiter for accept-error lines.
#[derive(Default)]
struct ErrorLog {
    last: Option<Instant>,
    suppressed: u64,
}

impl ErrorLog {
    /// Log `e` unless a line went out less than [`ACCEPT_LOG_EVERY`] ago. Returns whether it
    /// logged.
    fn record(&mut self, e: &std::io::Error, now: Instant) -> bool {
        if self.last.is_some_and(|t| now.duration_since(t) < ACCEPT_LOG_EVERY) {
            self.suppressed += 1;
            return false;
        }
        warn!(error = %e, suppressed = self.suppressed, "accept failed; retrying");
        self.last = Some(now);
        self.suppressed = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_errors_are_rate_limited() {
        let e = std::io::Error::from_raw_os_error(libc::EMFILE);
        let t0 = Instant::now();
        let mut log = ErrorLog::default();
        assert!(log.record(&e, t0));
        assert!(!log.record(&e, t0 + Duration::from_secs(1)));
        assert!(!log.record(&e, t0 + Duration::from_secs(9)));
        assert_eq!(log.suppressed, 2);
        assert!(log.record(&e, t0 + ACCEPT_LOG_EVERY));
        assert_eq!(log.suppressed, 0);
    }
}
