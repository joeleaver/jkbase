//! "Is this server process accepting connections yet?" — one shared signal per spawned process.
//!
//! A cold boot (wake, deploy, crash-restart) starts the tenant's server and the agent's `:80` at
//! nearly the same instant, but the app may take seconds to bind its port (a Rust/JVM/Node app
//! loading state, running migrations). Without a gate the first visitor request races the bind,
//! gets connection-refused, and is answered 502 — the 2026-12-10 penneyknightly incident. So the
//! request path waits on THIS signal instead of failing on the first refused connect.
//!
//! Threat model: the app is tenant code and may never listen, listen late on purpose, or die.
//! - **Bounded.** Each process gets a fixed startup window ([`STARTUP_WINDOW`]) from spawn. A
//!   request waits at most until that deadline; past it, a not-yet-listening server answers 503
//!   at once. The probe task dies at the deadline (or earlier), so nothing outlives the window.
//! - **No amplification.** Exactly ONE probe task per spawned process does the connect polling,
//!   whatever the request load; waiting requests only park on a `watch` receiver (no connects, no
//!   timers of their own beyond one `timeout_at`). Spawns are bounded by the supervisor's restart
//!   backoff, so a crash-looping app can't multiply probes either.
//! - **Exit is an event, not a poll.** A `pidfd` on the child turns its exit into a readable fd,
//!   so waiters are released the moment the process dies instead of sitting out the window.
//!
//! Phases only move forward ([`transition`]): `Starting` → `Ready` | `StartTimedOut` | `Exited`,
//! `StartTimedOut` → `Ready` (a late binder seen by the health loop or a request), and anything →
//! `Exited` (the health loop reaped it). `Exited` is terminal: a respawn gets a NEW [`Readiness`].

use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{info, warn};

/// How long after spawn a server may take to start accepting before requests stop waiting for it.
/// Generous enough for a cold JVM/Next.js start; requests that arrive later than this after spawn
/// don't wait at all. Bounds both the probe task's life and any one request's hold.
pub(crate) const STARTUP_WINDOW: Duration = Duration::from_secs(30);

/// Connect-poll cadence while starting. A refused loopback connect costs a few µs; the first
/// ACCEPTED one ends probing, so the app sees at most one empty probe connection (opened and
/// closed without a byte — on top of the health loop's existing 5 s connect check).
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// Bound on one probe connect: a full listen backlog can leave a loopback SYN unanswered, and the
/// probe must keep watching the exit fd and the deadline rather than hang in `connect`.
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Where a spawned server process is on the way to serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Spawned, not yet accepting, inside its startup window.
    Starting,
    /// Seen accepting a connection on its port.
    Ready,
    /// Its startup window passed without it accepting (it may still bind later).
    StartTimedOut,
    /// The process has exited.
    Exited,
}

/// A cheap, cloneable handle on one spawned process's [`Phase`].
#[derive(Clone)]
pub struct Readiness {
    inner: Arc<Inner>,
}

struct Inner {
    tx: watch::Sender<Phase>,
    deadline: Instant,
}

impl Readiness {
    /// Start tracking a process just spawned to serve `port`: spawns its single probe task.
    /// `pid` is the child's pid while it is still unreaped. Invariant: nothing may reap the child
    /// between its spawn and this call, so that the pidfd can't name a recycled pid. The agent has
    /// no `waitpid(-1)` reaper: whoever holds a [`Child`](tokio::process::Child) reaps it, and one
    /// that is tracked is the supervisor's, which looks only once it is listed. (The mail server's
    /// first-boot runs are reaped by who started them, and never tracked.) Must be called inside the tokio runtime.
    pub(crate) fn track(name: &str, port: u16, pid: Option<u32>, window: Duration) -> Self {
        Self::start(name, port, pid, window).0
    }

    /// [`track`](Self::track), also returning the probe task's handle (tests watch it end).
    fn start(
        name: &str,
        port: u16,
        pid: Option<u32>,
        window: Duration,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let deadline = Instant::now() + window;
        let (tx, _) = watch::channel(Phase::Starting);
        let inner = Arc::new(Inner { tx, deadline });
        let exit_fd = pid.and_then(|pid| match pidfd(pid) {
            Ok(fd) => Some(fd),
            Err(e) => {
                // Degrades to exit detection by the health loop's reap (≤ one pass late).
                warn!(server = name, pid, error = %e, "pidfd_open failed; exit noticed by health loop only");
                None
            }
        });
        let task = tokio::spawn(probe(
            Arc::downgrade(&inner),
            name.to_string(),
            port,
            exit_fd,
            deadline,
        ));
        (Self { inner }, task)
    }

    pub(crate) fn phase(&self) -> Phase {
        *self.inner.tx.borrow()
    }

    /// The server was seen accepting (health loop or a request's own connect).
    pub(crate) fn mark_ready(&self) {
        transition(&self.inner.tx, Phase::Ready);
    }

    /// The supervisor reaped the process.
    pub(crate) fn mark_exited(&self) {
        transition(&self.inner.tx, Phase::Exited);
    }

    /// Wait out `Starting` — until the phase moves on or the startup deadline passes, whichever
    /// is first — and return the phase then (never `Starting`). Returns at once in any other phase.
    pub(crate) async fn settled(&self) -> Phase {
        let mut rx = self.inner.tx.subscribe();
        // Only the verdict leaves this statement: `wait_for` returns a `watch::Ref`, a READ lock on
        // the channel. Alive while `phase` below read-locks again, it deadlocked with any
        // `transition` (a WRITE lock, even for a no-op) queued in between: the second read waits
        // behind the writer, the writer behind the first read. Both runtime workers block for good.
        let timed_out =
            tokio::time::timeout_at(self.inner.deadline, rx.wait_for(|p| *p != Phase::Starting))
                .await
                .is_err();
        if timed_out {
            // The window is over: record it here rather than racing the probe, which wakes on the
            // same deadline. A no-op if the probe (or anything else) settled it first.
            transition(&self.inner.tx, Phase::StartTimedOut);
        }
        self.phase()
    }
}

/// Apply a forward-only phase change (see the module doc); a backward or repeated one is a no-op.
fn transition(tx: &watch::Sender<Phase>, to: Phase) {
    tx.send_if_modified(|cur| {
        let allowed = match (*cur, to) {
            (Phase::Exited, _) => false,
            (_, Phase::Exited) => true,
            (Phase::Starting, _) => true,
            (Phase::StartTimedOut, Phase::Ready) => true,
            _ => false,
        };
        if allowed && *cur != to {
            *cur = to;
            true
        } else {
            false
        }
    });
}

/// The one probe per process: poll-connect until it accepts, the process exits, the deadline
/// passes, or the handle is dropped (a respawn replaced it) — whichever is first.
async fn probe(
    inner: Weak<Inner>,
    name: String,
    port: u16,
    exit_fd: Option<AsyncFd<OwnedFd>>,
    deadline: Instant,
) {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let exited = async {
        match &exit_fd {
            Some(fd) => {
                // A pidfd turns readable exactly when its process exits; an error on the fd is
                // treated the same (we can no longer tell, and the health loop reaps anyway).
                let _ = fd.readable().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(exited);
    let expired = tokio::time::sleep_until(deadline);
    tokio::pin!(expired);
    let mut tick = tokio::time::interval(PROBE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let outcome = loop {
        tokio::select! {
            biased;
            _ = &mut exited => break Phase::Exited,
            _ = &mut expired => break Phase::StartTimedOut,
            _ = tick.tick() => {
                // Stop if the handle is gone or something else already settled the phase.
                match inner.upgrade() {
                    Some(i) if *i.tx.borrow() == Phase::Starting => {}
                    _ => return,
                }
                // The connect races the exit and the deadline too, so a slow connect (a full
                // backlog) never holds waiters past either.
                tokio::select! {
                    biased;
                    _ = &mut exited => break Phase::Exited,
                    _ = &mut expired => break Phase::StartTimedOut,
                    attempt = tokio::time::timeout(
                        PROBE_CONNECT_TIMEOUT,
                        tokio::net::TcpStream::connect(addr),
                    ) => {
                        if let Ok(Ok(_stream)) = attempt {
                            break Phase::Ready;
                        }
                    }
                }
            }
        }
    };
    let Some(i) = inner.upgrade() else { return };
    transition(&i.tx, outcome);
    match outcome {
        Phase::Ready => info!(server = %name, port, "server is accepting connections"),
        Phase::StartTimedOut => warn!(
            server = %name,
            port,
            window_secs = STARTUP_WINDOW.as_secs(),
            "server did not start accepting within its startup window"
        ),
        Phase::Exited => warn!(server = %name, port, "server exited before it was ready"),
        Phase::Starting => {}
    }
}

/// `pidfd_open(2)` on `pid`, registered with the reactor for read-readiness (= process exit).
fn pidfd(pid: u32) -> std::io::Result<AsyncFd<OwnedFd>> {
    let pid = libc::pid_t::try_from(pid).map_err(std::io::Error::other)?;
    // SAFETY: plain syscall with integer args; a non-negative return is a fresh fd we now own.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = i32::try_from(fd).map_err(std::io::Error::other)?;
    // SAFETY: `fd` was just returned by pidfd_open and is owned by nothing else.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    AsyncFd::with_interest(owned, tokio::io::Interest::READABLE)
}

#[cfg(test)]
mod tests;
