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
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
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
    let mut errors = ErrorLog::new("accept failed; retrying");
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
    // control endpoints off the tenant ([R3]). Unknown ⇒ from the guest (refuse): failing closed
    // costs at most a host call on a socket that is already broken.
    let from_guest = match (stream.local_addr(), stream.peer_addr()) {
        (Ok(local), Ok(peer)) => from_inside_guest(local.ip(), peer.ip()),
        _ => true,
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
///
/// Holds against tenant code WITHOUT `CAP_NET_ADMIN` only. With it, a tenant can put a foreign
/// address beyond a veth in its own netns (or drop an address between connect and accept) and
/// pass as the host; such a tenant can also ptrace PID 1, so no in-guest fence stops it. The
/// load-bearing gates stay outside the guest's reach: the proxy's refusal, the edge-stamp fence,
/// and the `/_jkbase/db*` splice secret.
///
/// Not "peer == the bridge gateway": a guest root can alias the gateway address onto `lo` and
/// dial out from it, and the host side of a tap is topology, not something the agent should pin.
pub(crate) fn from_inside_guest(local: IpAddr, peer: IpAddr) -> bool {
    local.is_loopback() || peer.is_loopback() || peer == local || peer_is_own(peer, bind_probe)
}

/// Whether `probe` says `peer` is one of this guest's addresses. Only EADDRNOTAVAIL proves it
/// isn't: every other failure (EMFILE/ENFILE/ENOBUFS/ENOMEM — all of which the tenant can
/// induce by holding connections or pressuring memory) proves nothing, so it counts as own
/// (fail-closed: the host's call is refused until the shortage passes, never the reverse).
fn peer_is_own(peer: IpAddr, probe: impl FnOnce(IpAddr) -> std::io::Result<()>) -> bool {
    match probe(peer) {
        Ok(()) => true,
        Err(e) if e.raw_os_error() == Some(libc::EADDRNOTAVAIL) => false,
        Err(e) => {
            PROBE_ERRORS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record(&e, Instant::now());
            true
        }
    }
}

/// Bind a throwaway UDP socket to `ip` (port 0: no port is taken, no packet is sent).
fn bind_probe(ip: IpAddr) -> std::io::Result<()> {
    std::net::UdpSocket::bind((ip, 0)).map(drop)
}

/// Rate limiter for own-address probe failures, process-wide (connections are served on many
/// tasks; the log is the console).
static PROBE_ERRORS: Mutex<ErrorLog> = Mutex::new(ErrorLog::new(
    "own-address probe failed; treating the peer as inside the guest",
));

/// Rate limiter for a recurring error line.
struct ErrorLog {
    what: &'static str,
    last: Option<Instant>,
    suppressed: u64,
}

impl ErrorLog {
    const fn new(what: &'static str) -> Self {
        Self {
            what,
            last: None,
            suppressed: 0,
        }
    }

    /// Log `e` unless a line went out less than [`ACCEPT_LOG_EVERY`] ago. Returns whether it
    /// logged.
    fn record(&mut self, e: &std::io::Error, now: Instant) -> bool {
        if self.last.is_some_and(|t| now.duration_since(t) < ACCEPT_LOG_EVERY) {
            self.suppressed += 1;
            return false;
        }
        warn!(error = %e, suppressed = self.suppressed, "{}", self.what);
        self.last = Some(now);
        self.suppressed = 0;
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// Every IPv4 address on this test host's interfaces except loopback: stand-ins for the VM's
    /// eth0 address.
    pub(crate) fn own_non_loopback_v4() -> Vec<IpAddr> {
        let mut out = Vec::new();
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `head` with a list we only read, then free exactly once.
        unsafe {
            assert_eq!(libc::getifaddrs(&mut head), 0, "getifaddrs");
            let mut cur = head;
            while !cur.is_null() {
                let a = (*cur).ifa_addr;
                if !a.is_null() && i32::from((*a).sa_family) == libc::AF_INET {
                    let sin = &*(a as *const libc::sockaddr_in);
                    let v4 = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    if !v4.is_loopback() {
                        out.push(IpAddr::V4(v4));
                    }
                }
                cur = (*cur).ifa_next;
            }
            libc::freeifaddrs(head);
        }
        out
    }

    #[test]
    fn loopback_or_self_dial_is_from_the_guest() {
        let lo = ip("127.0.0.1");
        let local = ip("192.0.2.5");
        assert!(from_inside_guest(lo, lo));
        assert!(
            from_inside_guest(lo, ip("192.0.2.77")),
            "accepted on loopback"
        );
        assert!(from_inside_guest(local, lo), "peer on loopback");
        assert!(
            from_inside_guest(local, local),
            "peer is the accepting address"
        );
    }

    #[test]
    fn a_foreign_peer_is_not_from_the_guest() {
        // TEST-NET-1: never an address of the test host, so the real bind fails EADDRNOTAVAIL.
        assert!(!from_inside_guest(ip("192.0.2.5"), ip("192.0.2.77")));
    }

    #[test]
    fn a_peer_on_one_of_the_guests_own_addresses_is_from_the_guest() {
        // The real probe on an address the kernel owns (127/8 is all local on Linux; the
        // loopback short-circuit is bypassed by asking `peer_is_own` directly).
        assert!(peer_is_own(ip("127.0.0.2"), bind_probe));
        assert!(!peer_is_own(ip("192.0.2.77"), bind_probe));
        // And through `from_inside_guest`, for each interface address this host has (the VM's
        // eth0 case: a tenant dialing its own address, accepted on another).
        for own in own_non_loopback_v4() {
            assert!(from_inside_guest(ip("192.0.2.5"), own), "own address {own}");
        }
    }

    #[test]
    fn only_eaddrnotavail_proves_a_peer_foreign() {
        let peer = ip("172.16.0.1");
        let err = |code| move |_| Err(std::io::Error::from_raw_os_error(code));
        assert!(!peer_is_own(peer, err(libc::EADDRNOTAVAIL)));
        // Shortages a tenant can cause say nothing about the peer: they must not read as host.
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::EACCES,
        ] {
            assert!(
                peer_is_own(peer, err(code)),
                "errno {code} must fail closed"
            );
        }
        let no_errno = |_| Err(std::io::Error::other("no errno"));
        assert!(peer_is_own(peer, no_errno));
        assert!(peer_is_own(peer, |_| Ok(())));
    }

    #[test]
    fn accept_errors_are_rate_limited() {
        let e = std::io::Error::from_raw_os_error(libc::EMFILE);
        let t0 = Instant::now();
        let mut log = ErrorLog::new("test");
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
