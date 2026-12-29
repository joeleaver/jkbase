//! The visitor's connection, for an edge answer: one that takes a body too slowly is closed.
//!
//! An edge body holds a permit and memory for as long as it lives ([`super::limits`]), and it
//! lives until the visitor has taken it. Without this, a visitor that opens downloads and reads
//! nothing holds them for free, for good. So while an edge body is being sent, the connection
//! must take [`ReadLimitsConfig::visitor_min_bytes`] in every
//! [`ReadLimitsConfig::visitor_window`] in which it keeps the proxy waiting.
//!
//! What counts is what the visitor's side has ACKNOWLEDGED (written, less `SIOCOUTQ`), not what
//! could be written: the kernel takes a slow visitor's data in bursts of up to megabytes, and in
//! between nothing can be written for minutes although it reads on. And only a full socket counts
//! as waiting: a body slowed by its project's disk budget is not the visitor's doing.
//!
//! Everything else on the connection (a VM's answer, a WebSocket, a database relay) passes
//! through untouched.
//!
//! [`ReadLimitsConfig::visitor_min_bytes`]: super::ReadLimitsConfig::visitor_min_bytes
//! [`ReadLimitsConfig::visitor_window`]: super::ReadLimitsConfig::visitor_window

use super::ReadLimitsConfig;
use std::io;
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep, sleep_until};

/// A connection's mark, in its requests' extensions.
#[derive(Clone, Default)]
pub(crate) struct Visitor(Arc<Mark>);

#[derive(Default)]
struct Mark {
    /// How many edge bodies it is being sent.
    bodies: AtomicUsize,
    /// Whose the last of them is.
    sender: Mutex<Option<Arc<dyn Pace>>>,
    /// To be closed, whatever its pace.
    cut: AtomicBool,
    /// Its task, while it waits for the visitor.
    task: Mutex<Option<Waker>>,
}

/// An edge body being sent on a [`Visitor`]'s connection, until dropped.
pub(crate) struct Sending(Arc<Mark>);

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Visitor {
    /// `by`: who counts this visitor if it is too slow.
    pub(crate) fn sending(&self, by: Arc<dyn Pace>) -> Sending {
        *lock(&self.0.sender) = Some(by);
        self.0.bodies.fetch_add(1, Ordering::Relaxed);
        Sending(self.0.clone())
    }

    /// Close the connection now if a body is being sent on it, although the visitor keeps the pace.
    pub(crate) fn cut(&self) {
        self.0.cut.store(true, Ordering::SeqCst);
        if let Some(task) = lock(&self.0.task).take() {
            task.wake();
        }
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        if self.0.bodies.fetch_sub(1, Ordering::Relaxed) == 1 {
            // It was sent after all: the next answer is another matter.
            self.0.cut.store(false, Ordering::SeqCst);
        }
    }
}

/// Who sets the pace of a watched connection, and counts the visitors that don't keep it while it
/// sends to them.
pub(crate) trait Pace: Send + Sync {
    fn limits(&self) -> &ReadLimitsConfig;
    fn too_slow(&self);
}

/// An accepted connection. See the module docs.
pub struct VisitorStream {
    tcp: TcpStream,
    watch: Option<Watch>,
}

struct Watch {
    pace: Arc<dyn Pace>,
    visitor: Visitor,
    /// Bytes given to the socket so far.
    written: u64,
    slow: Option<Slow>,
}

/// A window in which the visitor keeps the proxy waiting.
struct Slow {
    ends: Pin<Box<Sleep>>,
    /// Bytes it had taken when the window began.
    taken: u64,
}

impl VisitorStream {
    /// The connection, and the mark to put in the extensions of its requests (`None` without a
    /// pace: nothing is watched).
    pub(crate) fn new(tcp: TcpStream, pace: Option<Arc<dyn Pace>>) -> (Self, Option<Visitor>) {
        let watch = pace.map(|pace| Watch {
            pace,
            visitor: Visitor::default(),
            written: 0,
            slow: None,
        });
        let visitor = watch.as_ref().map(|w| w.visitor.clone());
        (Self { tcp, watch }, visitor)
    }

    pub(crate) fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    /// Pass on what writing gave, unless the visitor has been too slow.
    fn watched(
        &mut self,
        cx: &mut Context<'_>,
        wrote: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        let Some(watch) = &mut self.watch else {
            return wrote;
        };
        if let Poll::Ready(Ok(n)) = wrote {
            watch.written += n as u64;
        }
        let mark = &watch.visitor.0;
        if mark.bodies.load(Ordering::Relaxed) == 0 {
            watch.slow = None;
            return wrote;
        }
        if wrote.is_pending() {
            // Before `cut` is read, so that one from here on wakes the task.
            *lock(&mark.task) = Some(cx.waker().clone());
        }
        if mark.cut.load(Ordering::SeqCst) {
            let _ = self.tcp.set_zero_linger();
            let why = "closed for another visitor's download";
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionAborted, why)));
        }
        match wrote {
            Poll::Ready(Ok(n)) => {
                // It had taken all there was: what kept it waiting since is not its doing.
                if watch.slow.is_some() && unsent(&self.tcp) <= n as u64 {
                    watch.slow = None;
                }
                wrote
            }
            Poll::Ready(Err(_)) => wrote,
            Poll::Pending => {
                if watch.poll_too_slow(cx, &self.tcp).is_pending() {
                    return Poll::Pending;
                }
                if let Some(sender) = &*lock(&watch.visitor.0.sender) {
                    sender.too_slow();
                }
                // What it didn't take goes now, not when the kernel gives up on it.
                let _ = self.tcp.set_zero_linger();
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the visitor took a static answer too slowly",
                )))
            }
        }
    }
}

impl Watch {
    /// Ready once a whole window has passed in which the visitor took too little.
    fn poll_too_slow(&mut self, cx: &mut Context<'_>, tcp: &TcpStream) -> Poll<()> {
        let limits = self.pace.limits();
        loop {
            let slow = match &mut self.slow {
                Some(slow) => {
                    if slow.ends.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    slow
                }
                none => {
                    let taken = self.written.saturating_sub(unsent(tcp));
                    let ends = Box::pin(sleep_until(Instant::now() + limits.visitor_window));
                    *none = Some(Slow { ends, taken });
                    continue;
                }
            };
            let taken = self.written.saturating_sub(unsent(tcp));
            if taken.saturating_sub(slow.taken) < limits.visitor_min_bytes {
                return Poll::Ready(());
            }
            self.slow = None;
        }
    }
}

/// Not watched, as without an edge.
impl From<TcpStream> for VisitorStream {
    fn from(tcp: TcpStream) -> Self {
        Self { tcp, watch: None }
    }
}

/// Bytes written to the socket that the other side hasn't acknowledged.
fn unsent(tcp: &TcpStream) -> u64 {
    let mut bytes: libc::c_int = 0;
    // SAFETY: SIOCOUTQ (the same request as TIOCOUTQ) writes one int, on an open descriptor.
    let rc = unsafe { libc::ioctl(tcp.as_raw_fd(), libc::TIOCOUTQ, &mut bytes) };
    if rc == 0 { bytes.max(0) as u64 } else { 0 }
}

impl AsyncRead for VisitorStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for VisitorStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.tcp).poll_write(cx, buf);
        self.watched(cx, wrote)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs);
        self.watched(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}
