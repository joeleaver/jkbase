//! Closing descriptors a hostile peer may have chosen, without ever waiting on them: what the edge
//! passes to attestation (`crate::mail::attest`), and the policy socket's streams, which the edge
//! can queue descriptors on (`jkbase-server`'s `mail_edge`).
//!
//! **Why a close can wait.** The final close of a TCP socket with `SO_LINGER` set waits for its
//! unsent data to go, up to the linger time (`inet_release`; `O_NONBLOCK` doesn't shorten it), and
//! a peer advertising a zero window makes that the whole linger, which may be unbounded. The edge
//! owns the socket's options and when its own copy goes, so it decides whether ours is the final
//! close and how long it takes. The same holds for descriptors sitting unread in a Unix stream we
//! close: the kernel closes them in our thread.
//!
//! **Why this one doesn't.** The kernel never lingers a close made by an exiting task
//! (`inet_release`: no timeout when `PF_EXITING`); the socket finishes its FIN on its own, as an
//! orphan, under the kernel's orphan limits. So [`release`] starts a thread that takes its own
//! copy of the descriptor table (`unshare(CLONE_FILES)`), the caller then closes its copies (never
//! the final ones: the thread holds them), and the thread exits, its table closed by the kernel
//! as it goes. The caller waits only for the copy: no close of a passed descriptor, anywhere,
//! waits on the edge, so there are no pending closes to bound, and a hostile edge's sockets pin
//! nothing of ours.
//!
//! The copy is the whole table (microseconds for thousands of descriptors): every other descriptor
//! of the process is held a moment longer, which delays nothing but its own final close, and that
//! too then runs without lingering. If `unshare` is refused (a seccomp filter), the thread closes
//! `held` itself the ordinary way: it may wait there, never in the caller.

use std::os::fd::{AsRawFd, RawFd};
use std::sync::mpsc::sync_channel;

/// Close every descriptor `held` owns (it may be anything that closes on drop: a `Vec<OwnedFd>`,
/// a stream, a tuple of them) without the caller waiting on any of them.
pub fn release<T: Send + 'static>(held: T) {
    let (copied_tx, copied_rx) = sync_channel::<bool>(1);
    let (fallback_tx, fallback_rx) = sync_channel::<Option<T>>(1);
    let spawned = std::thread::Builder::new()
        .name("fd-release".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            // SAFETY: unshare(CLONE_FILES) gives this thread its own copy of the descriptor table
            // and touches nothing else; Rust holds no descriptor of its own in this thread.
            let ok = unsafe { libc::unshare(libc::CLONE_FILES) } == 0;
            let _ = copied_tx.send(ok);
            // Wait until the caller's copies are closed (or `held` is handed over), then exit.
            if let Ok(Some(held)) = fallback_rx.recv() {
                drop(held);
            }
        });
    let copied = spawned.is_ok() && copied_rx.recv() == Ok(true);
    if copied {
        // Not the final close of anything the thread copied: it returns at once.
        drop(held);
        let _ = fallback_tx.send(None);
    } else if spawned.is_ok() {
        tracing::warn!("fd release: unshare(CLONE_FILES) refused; closing the ordinary way");
        let _ = fallback_tx.send(Some(held));
    } else {
        // No thread at all (out of threads): nowhere else to close it.
        tracing::error!("fd release: can't start a release thread; closing here");
        drop(held);
    }
}

/// `T`, released ([`release`]) rather than closed when dropped: for a descriptor dropped on the
/// async runtime whose close a peer may control (a stream it can queue descriptors on, a listener
/// whose backlog holds such streams).
pub struct Released<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Released<T> {
    pub fn new(inner: T) -> Self {
        Released(Some(inner))
    }

    pub fn get_ref(&self) -> &T {
        self.0.as_ref().expect("present until dropped")
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("present until dropped")
    }
}

impl<T: Send + 'static> Drop for Released<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            release(inner);
        }
    }
}

impl<T: Send + AsRawFd + 'static> AsRawFd for Released<T> {
    fn as_raw_fd(&self) -> RawFd {
        self.get_ref().as_raw_fd()
    }
}
