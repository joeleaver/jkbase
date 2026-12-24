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
use tokio::sync::Notify;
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
    /// The client spoke last: it waits for an answer.
    asked: AtomicBool,
    /// It got one: the deadline has moved closer.
    answered: Notify,
}

impl Clock {
    fn mark(&self) {
        let ms = self.start.elapsed().as_millis() as u64;
        self.last_ms.fetch_max(ms, Ordering::Relaxed);
    }
    fn last(&self) -> Instant {
        self.start + Duration::from_millis(self.last_ms.load(Ordering::Relaxed))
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
        asked: AtomicBool::new(false),
        answered: Notify::new(),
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
            let (quiet, end) = if drained_at.is_some() {
                let waiting = clock.asked.load(Ordering::Relaxed) && !down_done;
                let quiet = if waiting {
                    limits.drain_max
                } else {
                    limits.drain_quiet
                };
                (quiet, End::Drained)
            } else if up_done || down_done {
                (limits.linger, End::Closed)
            } else {
                (limits.idle, End::Idle)
            };
            let now = Instant::now();
            let mut due = clock.last() + quiet;
            if let Some(hard) = drained_at {
                due = due.min(hard);
            }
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
                    drained_at = Some(Instant::now() + limits.drain_max);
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
                _ = clock.answered.notified() => {}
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
        if clock.asked.swap(from_client, Ordering::Relaxed) && !from_client {
            clock.answered.notify_one();
        }
        clock.mark();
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
    }
    match tokio::time::timeout(limits.linger, wr.shutdown()).await {
        Ok(_) => Pumped::Ended,
        Err(_) => Pumped::Stalled,
    }
}

#[cfg(test)]
mod tests;
