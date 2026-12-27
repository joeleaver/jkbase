//! Capturing the log of the code under test, on this thread.

use std::sync::OnceLock;
use tracing::Dispatch;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, registry};

/// Send what this thread logs to `sub` until the guard is dropped. Use this, not `set_default`:
/// while a process has a single subscriber, tracing asks only the thread that reaches a log line
/// first whether anybody wants it. If that is another test's, which has none, the line is off for
/// all. A second subscriber, kept for good, has it ask them all. It wants nothing, so that no line is
/// looked at, and settled for good, before `sub` is there.
pub(crate) fn capture(sub: impl Into<Dispatch>) -> DefaultGuard {
    static SECOND: OnceLock<Dispatch> = OnceLock::new();
    SECOND.get_or_init(|| Dispatch::new(registry().with(LevelFilter::OFF)));
    tracing::dispatcher::set_default(&sub.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);

    impl Write for Kept {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(b)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Fails without the second subscriber only while no other test captures: run it alone to see.
    #[test]
    fn a_line_another_thread_reached_first_is_captured() {
        let said = || tracing::info!("reached");
        let kept = Kept::default();
        let to = kept.clone();
        let _log = capture(
            tracing_subscriber::fmt()
                .with_writer(move || to.clone())
                .finish(),
        );
        std::thread::spawn(said).join().unwrap();
        said();
        let log = String::from_utf8(kept.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("reached").count(), 1, "{log}");
    }
}
