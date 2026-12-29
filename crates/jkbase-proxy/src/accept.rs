//! What an accept loop does when `accept` fails.
//!
//! Out of file descriptors, `accept` fails at once and leaves the connection queued, so a loop that
//! just goes on spins on a core and writes its log line a hundred thousand times a second. Whoever
//! holds enough connections open can bring that about.

use std::io::{Error, ErrorKind};
use std::time::Duration;
use tokio::time::Instant;
use tracing::error;

/// For connections already open to end and free their descriptors.
const PAUSE: Duration = Duration::from_millis(100);
/// At most one line in this time, with the number of those left out.
const LOG_EVERY: Duration = Duration::from_secs(10);

/// One accept loop's failures.
pub struct AcceptErrors {
    listener: &'static str,
    logged: Option<Instant>,
    left_out: u64,
}

impl AcceptErrors {
    pub const fn new(listener: &'static str) -> Self {
        Self {
            listener,
            logged: None,
            left_out: 0,
        }
    }

    /// `accept` failed with `e`: log it, and wait before the next one.
    pub async fn failed(&mut self, e: &Error) {
        // That connection's own end, not a shortage: with a pause, whoever aborts connections
        // would slow everyone else's.
        if matches!(
            e.kind(),
            ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
        ) {
            return;
        }
        if self.logged.is_none_or(|at| at.elapsed() >= LOG_EVERY) {
            error!(listener = self.listener, error = %e, left_out = self.left_out, "accept failed; retrying");
            self.logged = Some(Instant::now());
            self.left_out = 0;
        } else {
            self.left_out += 1;
        }
        tokio::time::sleep(PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_shortage_pauses_the_loop_and_an_aborted_connection_does_not() {
        let start = Instant::now();
        let mut errors = AcceptErrors::new("test");
        for _ in 0..50 {
            errors.failed(&ErrorKind::ConnectionAborted.into()).await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);

        for _ in 0..50 {
            errors.failed(&Error::from_raw_os_error(24)).await; // EMFILE
        }
        assert!(start.elapsed() >= 50 * PAUSE);
        assert_eq!(errors.left_out, 49, "one line for all of them");
    }
}
