//! Bytes both ways between a client and its mail VM.
//!
//! Its own loop rather than the one database relays and WebSockets use: a mail session has to end
//! soon after either side is gone (a VM that died must not keep the client's slot, nor a client
//! that left keep the VM awake), and at a server upgrade a message being sent gets a moment.

use super::MailLimits;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How often a session with traffic says so.
const STAMP_EVERY: Duration = Duration::from_secs(30);
/// For saying goodbye to both sides at the end.
const CLOSE: Duration = Duration::from_secs(1);

/// Why the session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// Both sides closed, or one did and the other had nothing more to say.
    Closed,
    Idle,
    /// One side stopped taking what the other sent.
    Stalled,
    Cut,
    Drained,
}

/// When a byte last moved, and which way.
struct Clock {
    start: Instant,
    last_ms: AtomicU64,
    /// When the client last spoke; 0 if it never has.
    client_ms: AtomicU64,
    /// The client spoke last: it waits for an answer.
    asked: AtomicBool,
    /// Bytes from the VM are in hand, not yet taken by the client.
    passing: AtomicBool,
}

impl Clock {
    fn mark(&self) {
        self.last_ms.store(self.now_ms(), Ordering::Relaxed);
    }
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn at(&self, ms: &AtomicU64) -> Instant {
        self.start + Duration::from_millis(ms.load(Ordering::Relaxed))
    }
    fn last(&self) -> Instant {
        self.at(&self.last_ms)
    }

    /// Whether the client may still be owed an answer, in a drain begun at `drain`. A guess: the
    /// relay doesn't read the protocol, so a byte from the VM may answer an earlier command, not
    /// the message just sent. Hence a client that spoke shortly before the drain, or since, counts
    /// whatever the VM has said. Still cut early: one whose message ended longer ago, got only
    /// such an earlier reply since, and is being stored to this moment.
    fn owed(&self, drain: Instant, recent: Duration) -> bool {
        let spoke = self.client_ms.load(Ordering::Relaxed) > 0;
        self.asked.load(Ordering::Relaxed)
            || self.passing.load(Ordering::Relaxed)
            || (spoke && self.at(&self.client_ms) + recent > drain)
    }
}

/// Relay until the session ends. `stamp` is awaited at most every [`STAMP_EVERY`], and only if
/// bytes moved since.
pub(super) async fn relay<C, V, F>(
    client: C,
    vm: V,
    limits: &MailLimits,
    cut: &CancellationToken,
    drain: &CancellationToken,
    stamp: impl Fn() -> F,
) -> End
where
    C: AsyncRead + AsyncWrite + Unpin,
    V: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = ()>,
{
    let clock = Clock {
        start: Instant::now(),
        last_ms: AtomicU64::new(0),
        client_ms: AtomicU64::new(0),
        asked: AtomicBool::new(false),
        passing: AtomicBool::new(false),
    };
    let (mut client_rd, mut client_wr) = tokio::io::split(client);
    let (mut vm_rd, mut vm_wr) = tokio::io::split(vm);
    let end = {
        let up = pump(&mut client_rd, &mut vm_wr, &clock, true, limits);
        let down = pump(&mut vm_rd, &mut client_wr, &clock, false, limits);
        tokio::pin!(up, down);
        let (mut up_done, mut down_done) = (false, false);
        let mut drained_at: Option<Instant> = None;
        let mut stamped = clock.start;
        let mut next_stamp = clock.start + STAMP_EVERY;
        loop {
            if up_done && down_done {
                break End::Closed;
            }
            let (due, end) = if let Some(at) = drained_at {
                // Counted from the drain, not from the last byte: that may be long ago, and the
                // answer about to come.
                let hard = at + limits.drain_max;
                let due = if clock.owed(at, limits.drain_max) {
                    hard
                } else {
                    hard.min(clock.last() + limits.drain_quiet)
                };
                (due, End::Drained)
            } else if up_done || down_done {
                (clock.last() + limits.linger, End::Closed)
            } else {
                (clock.last() + limits.idle, End::Idle)
            };
            let now = Instant::now();
            if now >= due {
                break end;
            }
            if now >= next_stamp {
                let last = clock.last();
                if last > stamped {
                    stamp().await;
                    stamped = last;
                }
                next_stamp = now + STAMP_EVERY;
            }
            tokio::select! {
                _ = cut.cancelled() => break End::Cut,
                _ = drain.cancelled(), if drained_at.is_none() => {
                    drained_at = Some(Instant::now());
                }
                end = &mut up, if !up_done => {
                    if end == Pumped::Stalled { break End::Stalled; }
                    up_done = true;
                    clock.mark();
                }
                end = &mut down, if !down_done => {
                    if end == Pumped::Stalled { break End::Stalled; }
                    down_done = true;
                    clock.mark();
                }
                _ = tokio::time::sleep_until(due.min(next_stamp)) => {}
            }
        }
    };
    let _ = tokio::time::timeout(CLOSE, async {
        tokio::join!(client_wr.shutdown(), vm_wr.shutdown())
    })
    .await;
    end
}

#[derive(PartialEq, Eq)]
enum Pumped {
    Ended,
    Stalled,
}

/// One direction, until its source ends or either side fails; then the end is passed on.
async fn pump<R, W>(
    rd: &mut R,
    wr: &mut W,
    clock: &Clock,
    from_client: bool,
    limits: &MailLimits,
) -> Pumped
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    loop {
        let n = match rd.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        clock.mark();
        clock.asked.store(from_client, Ordering::Relaxed);
        if from_client {
            clock
                .client_ms
                .store(clock.now_ms().max(1), Ordering::Relaxed);
        } else {
            clock.passing.store(true, Ordering::Relaxed);
        }
        let pass = async {
            wr.write_all(&buf[..n]).await?;
            // The flush matters: rustls may hold the tail of a large message until the next write.
            wr.flush().await
        };
        match tokio::time::timeout(limits.stall, pass).await {
            Ok(Ok(())) => clock.mark(),
            Ok(Err(_)) => break,
            Err(_) => return Pumped::Stalled,
        }
        if !from_client {
            clock.passing.store(false, Ordering::Relaxed);
        }
    }
    // Over TLS closing is a write too: a client that takes nothing would hold it up for good.
    match tokio::time::timeout(limits.linger, wr.shutdown()).await {
        Ok(_) => Pumped::Ended,
        Err(_) => Pumped::Stalled,
    }
}

#[cfg(test)]
mod tests;
