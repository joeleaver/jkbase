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
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, warn};

/// Pause after a failed `accept`, so an fd/memory shortage isn't a hot loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// At most one accept-error line per this interval (with a count of those suppressed).
const ACCEPT_LOG_EVERY: Duration = Duration::from_secs(10);

/// Accept and serve connections until the process ends. Never returns.
pub(crate) async fn accept_forever(listener: TcpListener, state: Arc<AgentState>) -> ! {
    accept_loop(listener, move |stream| serve(stream, state.clone())).await
}

/// `accept` calls that failed, process-wide (the tests check the error path really ran).
static ACCEPT_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hand every accepted connection to `on_conn`; no accept error ends the loop.
async fn accept_loop(listener: TcpListener, mut on_conn: impl FnMut(TcpStream)) -> ! {
    let mut errors = ErrorLog::default();
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => on_conn(stream),
            Err(e) => {
                ACCEPT_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                errors.record(&e, Instant::now());
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
        }
    }
}

/// Serve one connection's HTTP/1 requests on its own task.
fn serve(stream: TcpStream, state: Arc<AgentState>) {
    // Whether the connection comes from inside this guest (the tenant app) rather than the
    // host, which reaches the agent over eth0 from the bridge gateway. Fences the `/_jkbase/*`
    // control endpoints off the tenant ([R3]). Unknown ⇒ not from the guest (allow) so a
    // socket-address glitch can't break host health checks — the proxy's own refusal and the
    // edge-stamp fence still stand, and the /_jkbase/db splice secret is the real gate there.
    let from_guest = match (stream.local_addr(), stream.peer_addr()) {
        (Ok(local), Ok(peer)) => from_inside_guest(local.ip(), peer.ip()),
        _ => false,
    };
    tokio::spawn(async move {
        let io = TokioIo::new(stream);
        let svc = service_fn(move |req| handle_request(state.clone(), req, from_guest));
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
                // hyper's Display names only the kind ("connection error"): add the cause.
                let cause = std::error::Error::source(&e).map(|c| c.to_string());
                warn!(error = %e, cause = cause.as_deref().unwrap_or(""), "connection error");
            }
        }
    });
}

/// A connection originates inside this guest when it arrived on loopback or its peer is one of
/// the guest's OWN addresses: a tenant process dialing the VM's eth0 address (or the L4 flow
/// alias on `lo`, or any address it added) is accepted on a non-loopback address, so the
/// accepting side alone can't tell it from the host. An address is the guest's own iff a socket
/// can bind it — exact for every address the kernel owns, with no list to keep current. (A guest
/// root that turns on `ip_nonlocal_bind` only refuses its own agent to the host: fail-closed.)
pub(crate) fn from_inside_guest(local: std::net::IpAddr, peer: std::net::IpAddr) -> bool {
    local.is_loopback()
        || peer.is_loopback()
        || peer == local
        || std::net::UdpSocket::bind((peer, 0)).is_ok()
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
    fn a_connection_from_the_guests_own_address_is_from_the_guest() {
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        // This test host's own non-loopback address stands in for the VM's eth0 address.
        let own = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
            .and_then(|s| s.local_addr())
            .map(|a| a.ip())
            .ok()
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
        assert!(from_inside_guest(lo, lo));
        if let Some(own) = own {
            assert!(
                from_inside_guest(own, own),
                "app dialing its own eth0 address"
            );
            assert!(from_inside_guest(own, lo));
        }
        // The host's bridge gateway (and any foreign peer) is not one of the guest's addresses.
        let gw: std::net::IpAddr = "192.0.2.77".parse().unwrap();
        let local = own.unwrap_or_else(|| "172.16.0.50".parse().unwrap());
        assert!(!from_inside_guest(local, gw));
    }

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

    /// Env var that turns [`accept_loop_child`] on: it runs only inside the child process
    /// [`emfile_never_ends_the_accept_loop`] starts with a tiny fd limit.
    const CHILD: &str = "JKBASE_AGENT_EMFILE_CHILD";

    /// The old loop's `accept().await?` ended `main` — PID 1 — at the first EMFILE. With 64 fds,
    /// held connections exhaust the budget so `accept` fails; once they're released the same
    /// loop must serve again. Runs in a child process: the fd limit is per process.
    #[test]
    fn emfile_never_ends_the_accept_loop() {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "serve::tests::accept_loop_child", "--ignored", "--nocapture"])
            .env(CHILD, "1");
        let limit = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
        // SAFETY: only setrlimit(2) between fork and exec, on a value computed before the fork.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("SERVED AFTER EMFILE"),
            "child failed: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "run by emfile_never_ends_the_accept_loop in a child with a 64-fd limit"]
    async fn accept_loop_child() {
        use std::sync::Mutex;
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let held: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let served = Arc::new(tokio::sync::Notify::new());
        let (h, n) = (held.clone(), served.clone());
        let lp = tokio::spawn(accept_loop(listener, move |s| {
            h.lock().unwrap().push(s);
            n.notify_one();
        }));
        // Connect until the process is out of fds: clients and accepted sockets share the limit,
        // so the loop's `accept` runs into EMFILE with connections still queued.
        let mut clients = Vec::new();
        while let Ok(c) = tokio::net::TcpStream::connect(addr).await {
            clients.push(c);
        }
        tokio::time::sleep(ACCEPT_BACKOFF * 3).await;
        assert!(!lp.is_finished(), "the accept loop ended");
        let failures = ACCEPT_FAILURES.load(std::sync::atomic::Ordering::Relaxed);
        assert!(failures > 0, "accept never failed: the fd budget wasn't exhausted");
        // Free everything; a fresh connection must be served by the same loop.
        held.lock().unwrap().clear();
        clients.clear();
        tokio::time::sleep(ACCEPT_BACKOFF * 2).await;
        let before = held.lock().unwrap().len();
        let _c = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while held.lock().unwrap().len() <= before {
                served.notified().await;
            }
        })
        .await
        .expect("not served after EMFILE");
        assert!(!lp.is_finished());
        println!("SERVED AFTER EMFILE");
    }
}
