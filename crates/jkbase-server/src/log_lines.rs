//! One log event is one journal line. Errors and names in the log carry text tenants chose; a line
//! break in one would let its owner write a whole line of the server's own, and what follows the
//! journal (tools/backup-watch) acts on those.

use std::io::{self, Write};
use std::time::Duration;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Log to stdout, by `RUST_LOG`, or from INFO up without it; one line an event.
pub(crate) fn init() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(OneLine(io::stdout))
        .init();
}

/// A quiet server logs nothing for hours, and so does one whose log no longer gets anywhere.
/// tools/backup-watch tells the two apart by this line, and counts on this interval.
const SIGN_OF_LIFE: Duration = Duration::from_secs(300);

pub(crate) async fn sign_of_life() {
    let mut tick = tokio::time::interval(SIGN_OF_LIFE);
    loop {
        tick.tick().await;
        tracing::info!("still logging");
    }
}

/// Hands out writers that take one whole event at a time, as the `fmt` layer writes them.
struct OneLine<M>(M);

struct Line<W>(W);

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for OneLine<M> {
    type Writer = Line<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        Line(self.0.make_writer())
    }
}

impl<W: Write> Write for Line<W> {
    /// `event` is all of one event: its last line break is its end, any other is somebody's text.
    /// journald ends a line at a NUL too.
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        let (body, end) = match event.strip_suffix(b"\n") {
            Some(body) => (body, &b"\n"[..]),
            None => (event, &b""[..]),
        };
        if !body.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
            self.0.write_all(event)?;
            return Ok(event.len());
        }
        let mut line = Vec::with_capacity(event.len() + 16);
        for b in body {
            match b {
                b'\n' => line.extend_from_slice(b"\\n"),
                b'\r' => line.extend_from_slice(b"\\r"),
                0 => line.extend_from_slice(b"\\0"),
                b => line.push(*b),
            }
        }
        line.extend_from_slice(end);
        self.0.write_all(&line)?;
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);

    impl Write for Kept {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The text a tenant would need to write a line of the server's own, in each place a log
    /// statement can put it.
    #[test]
    fn no_text_in_an_event_begins_a_line() {
        let kept = Kept::default();
        let k = kept.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(true)
            .with_writer(OneLine(move || k.clone()))
            .finish();
        let evil = "x\n\u{1b}[2m2026-01-01T00:00:00Z\u{1b}[0m forged\r\0y\n";
        tracing::subscriber::with_default(sub, || {
            tracing::info!(project = %evil, error = ?evil, "failed: {evil}");
            tracing::info!(target: "jkbase_x", project = %"p", "VM awake");
        });
        let out = String::from_utf8(kept.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines.len(), 3, "two events, two lines: {out:?}");
        assert!(lines[0].contains("forged") && lines[0].starts_with("\u{1b}[2m"));
        assert!(!out.contains(['\r', '\0']));
        // The form tools/backup-watch/watch.py reads. Another one, and it must learn it.
        let form = "\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \u{1b}[2mjkbase_x\u{1b}[0m\u{1b}[2m:\u{1b}[0m \
                    VM awake \u{1b}[3mproject\u{1b}[0m\u{1b}[2m=\u{1b}[0mp";
        assert!(lines[1].ends_with(form), "{:?}", lines[1]);
        assert!(lines[2].is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_server_still_logs() {
        let kept = Kept::default();
        let k = kept.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(OneLine(move || k.clone()))
            .finish();
        let _on = tracing::subscriber::set_default(sub);
        let two_more = SIGN_OF_LIFE * 2 + Duration::from_secs(1);
        assert!(
            tokio::time::timeout(two_more, sign_of_life())
                .await
                .is_err()
        );
        let out = String::from_utf8(kept.0.lock().unwrap().clone()).unwrap();
        assert_eq!(out.matches("still logging").count(), 3, "{out:?}");
    }
}
