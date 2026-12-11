//! The agent's own log output: the guest's serial console, written OFF the async runtime.
//!
//! As PID 1 the agent's stdout is `/dev/console` — the emulated 8250 UART, which drains one byte
//! per VM exit. `tracing_subscriber::fmt` writes synchronously, under stdout's lock, from whatever
//! thread logs. So every tokio worker that logged waited on the UART: under a burst of log lines
//! (one per aborted client connection) the workers spent their time queued on the console, tasks
//! piled up holding their sockets until `accept` hit EMFILE (reproduced on-box,
//! `agent_keeps_accepting_under_a_console_log_flood`), and a console that stops draining
//! altogether parks every worker that logs for good — the runtime, and with it the accept loop,
//! stops while the guest kernel stays up: pimble, 2026-12-11.
//!
//! Lines now go through a bounded queue to one dedicated writer thread. A slow console delays
//! only that thread; a full queue DROPS lines (counted, reported when the console drains again)
//! rather than ever blocking a caller.

use std::io::Write;
use tracing_appender::non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard};

/// Lines buffered for the console before new ones are dropped. A few hundred KiB at most; ample
/// for any burst a healthy console clears in a second.
const QUEUE_LINES: usize = 4096;

/// Install the global subscriber. The returned guard must live as long as the process (PID 1
/// never returns from `main`; dropping it flushes the queue on the way out otherwise).
pub(crate) fn init() -> WorkerGuard {
    let (writer, guard) = writer(std::io::stdout());
    tracing_subscriber::fmt().with_writer(writer).init();
    guard
}

/// A lossy, non-blocking writer over `sink`.
pub(crate) fn writer<W: Write + Send + 'static>(sink: W) -> (NonBlocking, WorkerGuard) {
    NonBlockingBuilder::default()
        .lossy(true)
        .buffered_lines_limit(QUEUE_LINES)
        .thread_name("console-log")
        .finish(sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// A console that has stopped draining: every write blocks until the test lets it go.
    struct Stalled(mpsc::Receiver<()>);
    impl Write for Stalled {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Logging must never wait on the console: with the console wedged, far more lines than the
    /// queue holds are written in well under a second (each would block forever, synchronously).
    #[test]
    fn a_stalled_console_never_blocks_a_logger() {
        let (release, rx) = mpsc::channel();
        let (mut w, guard) = writer(Stalled(rx));
        let t0 = Instant::now();
        for i in 0..QUEUE_LINES * 4 {
            w.write_all(format!("line {i}\n").as_bytes()).unwrap();
        }
        assert!(t0.elapsed() < Duration::from_secs(1), "logging blocked: {:?}", t0.elapsed());
        // Unwedge it so the writer thread (and the guard's flush on drop) can finish.
        drop(release);
        drop(guard);
    }
}
