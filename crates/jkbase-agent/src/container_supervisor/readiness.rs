//! "Is this server accepting connections yet?" — one shared signal per server, across restarts.
//!
//! A cold boot (wake, deploy, crash-restart) starts the tenant's server and the agent's `:80` at
//! nearly the same instant, but the app may take seconds to bind its port (a Rust/JVM/Node app
//! loading state, running migrations). Without a gate the first visitor request races the bind,
//! gets connection-refused, and is answered 502 — the 2026-12-10 penneyknightly incident. So the
//! request path waits on THIS signal instead of failing on the first refused connect.
//!
//! Threat model: the app is tenant code and may never listen, listen late on purpose, or die.
//! - **Bounded.** Each process gets a fixed startup window ([`STARTUP_WINDOW`]) from spawn, and so
//!   does the start before it, which the disk may hold up for good. A request waits at most until
//!   that deadline; past it, a not-yet-listening server answers 503 at once. The probe task dies at
//!   the deadline (or earlier), so nothing outlives the window.
//! - **No amplification.** Exactly ONE probe task per start and per process does the connect
//!   polling, whatever the request load; waiting requests only park on a `watch` receiver (no
//!   connects, no timers of their own beyond one `timeout_at`). Spawns are bounded by the
//!   supervisor's restart backoff, so a crash-looping app can't multiply probes either.
//! - **Exit is an event, not a poll.** A `pidfd` on the child turns its exit into a readable fd,
//!   so waiters are released the moment the process dies instead of sitting out the window.
//!
//! A start under way is a turn of its own, and the process it gives the next ([`Readiness::next`]).
//! The start is probed too: an orphan of the last process (a start command that daemonizes) may
//! serve the port, and is served without waiting for the start.
//!
//! Within a turn phases only move forward ([`transition`]): `Starting` → `Ready` | `StartTimedOut`
//! | `Exited`, `StartTimedOut` → `Ready` (a late binder seen by the health loop or a request), and
//! anything → `Exited` (the health loop reaped it, or the start failed). `Exited` lasts until the
//! next turn: what is learnt of one turn is never taken for a later one.

use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{info, warn};

/// How long after spawn a server may take to start accepting before requests stop waiting for it,
/// and how long they wait for the spawn itself.
/// Generous enough for a cold JVM/Next.js start; requests that arrive later than this after spawn
/// don't wait at all. Bounds both the probe task's life and any one request's hold.
pub(crate) const STARTUP_WINDOW: Duration = Duration::from_secs(30);

/// Connect-poll cadence while starting. A refused loopback connect costs a few µs; the first
/// ACCEPTED one ends the turn's probing, so the app sees at most one empty probe connection a turn
/// (opened and closed without a byte — on top of the health loop's existing 5 s connect check).
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// Bound on one probe connect: a full listen backlog can leave a loopback SYN unanswered, and the
/// probe must keep watching the exit fd and the deadline rather than hang in `connect`.
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Where a server is on the way to serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Being started or spawned, not yet accepting, inside its startup window.
    Starting,
    /// Seen accepting a connection on its port.
    Ready,
    /// Its startup window passed without it accepting (it may still be started, or bind, later).
    StartTimedOut,
    /// The process has exited, or its start failed.
    Exited,
}

/// A cheap, cloneable handle on one server's [`State`], the same one for all its processes: who
/// took it before a restart waits for the restart too.
#[derive(Clone)]
pub struct Readiness {
    inner: Arc<Inner>,
}

struct Inner {
    tx: watch::Sender<State>,
}

/// How far a server is, and in which turn: each start begun is one, and each process it gives.
#[derive(Debug, Clone, Copy)]
pub(crate) struct State {
    pub phase: Phase,
    turn: u64,
    /// When the turn's startup window ends.
    deadline: Instant,
}

impl Readiness {
    /// Start tracking a server whose first process was just spawned to serve `port`; `pid` and the
    /// rest as for [`next`](Self::next). Must be called inside the tokio runtime.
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
        let (tx, _) = watch::channel(State {
            phase: Phase::Exited,
            turn: 0,
            deadline: Instant::now(),
        });
        let new = Self {
            inner: Arc::new(Inner { tx }),
        };
        let task = new.begin(name, port, pid, window);
        (new, task)
    }

    /// The next turn: a start was begun (no `pid` yet), or its process is there. Spawns the turn's
    /// single probe task.
    ///
    /// `pid` is the child's pid while it is still unreaped. Invariant: nothing may reap the child
    /// between its spawn and this call, so that the pidfd can't name a recycled pid. The agent has
    /// no `waitpid(-1)` reaper: whoever holds a [`Child`](tokio::process::Child) reaps it, and one
    /// that is tracked is the supervisor's, which looks only once it is listed. (The mail server's
    /// first-boot runs are reaped by who started them, and never tracked.) Must be called inside
    /// the tokio runtime.
    pub(crate) fn next(&self, name: &str, port: u16, pid: Option<u32>, window: Duration) {
        self.begin(name, port, pid, window);
    }

    fn begin(
        &self,
        name: &str,
        port: u16,
        pid: Option<u32>,
        window: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let deadline = Instant::now() + window;
        let mut turn = 0;
        self.inner.tx.send_modify(|now| {
            turn = now.turn + 1;
            *now = State {
                phase: Phase::Starting,
                turn,
                deadline,
            };
        });
        let exit_fd = pid.and_then(|pid| match pidfd(pid) {
            Ok(fd) => Some(fd),
            Err(e) => {
                // Degrades to exit detection by the health loop's reap (≤ one pass late).
                warn!(server = name, pid, error = %e, "pidfd_open failed; exit noticed by health loop only");
                None
            }
        });
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(probe(
            inner,
            turn,
            name.to_string(),
            port,
            exit_fd,
            deadline,
        ))
    }

    pub(crate) fn phase(&self) -> Phase {
        self.inner.tx.borrow().phase
    }

    /// The supervisor saw the server accepting.
    pub(crate) fn mark_ready(&self) {
        transition(&self.inner.tx, None, Phase::Ready);
    }

    /// A request that was let through as `seen` could connect. Says nothing of a later turn.
    pub(crate) fn connected(&self, seen: State) {
        transition(&self.inner.tx, Some(seen.turn), Phase::Ready);
    }

    /// The process was reaped and none is started yet, or the start failed.
    pub(crate) fn mark_exited(&self) {
        transition(&self.inner.tx, None, Phase::Exited);
    }

    /// Wait out `Starting` — until the phase moves on or the startup deadline passes, whichever
    /// is first — and return the state then (never `Starting`). Returns at once in any other phase.
    ///
    /// Who waits for a start waits for its process too, with that one's deadline, but for no start
    /// after it: two windows at most.
    pub(crate) async fn settled(&self) -> State {
        let mut rx = self.inner.tx.subscribe();
        // The state is copied out: the `watch::Ref` it comes in is a READ lock on the channel.
        // Alive while the channel is read again, it deadlocked with any `transition` (a WRITE lock,
        // even for a no-op) queued in between: the second read waits behind the writer, the writer
        // behind the first read. Both runtime workers block for good.
        let mut seen = *rx.borrow_and_update();
        let last = seen.turn + 1;
        while seen.phase == Phase::Starting && seen.turn <= last {
            let changed = tokio::time::timeout_at(seen.deadline, rx.changed()).await;
            if changed.is_err() {
                // The window is over: record it here rather than racing the probe, which wakes on
                // the same deadline. A no-op if anything else settled the turn first.
                transition(&self.inner.tx, Some(seen.turn), Phase::StartTimedOut);
            }
            seen = *rx.borrow_and_update();
        }
        if seen.phase == Phase::Starting {
            // What it waited for came to an end, and this is a later start.
            seen.phase = Phase::Exited;
        }
        seen
    }
}

/// Apply a forward-only phase change (see the module doc), if it is still `turn` where one is
/// given; a backward or repeated one is a no-op.
fn transition(tx: &watch::Sender<State>, turn: Option<u64>, to: Phase) {
    tx.send_if_modified(|cur| {
        let allowed = match (cur.phase, to) {
            (Phase::Exited, _) => false,
            (_, Phase::Exited) => true,
            (Phase::Starting, _) => true,
            (Phase::StartTimedOut, Phase::Ready) => true,
            _ => false,
        };
        let same_turn = turn.is_none_or(|turn| turn == cur.turn);
        if allowed && same_turn && cur.phase != to {
            cur.phase = to;
            true
        } else {
            false
        }
    });
}

/// The one probe per turn: poll-connect until it accepts, the process exits, the deadline passes,
/// the next turn begins, or the handle is dropped — whichever is first.
async fn probe(
    inner: Weak<Inner>,
    turn: u64,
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
                // Stop if the handle or the turn is gone, or something else already settled it.
                let now = inner.upgrade().map(|i| *i.tx.borrow());
                if !now.is_some_and(|now| now.turn == turn && now.phase == Phase::Starting) {
                    return;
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
    transition(&i.tx, Some(turn), outcome);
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
