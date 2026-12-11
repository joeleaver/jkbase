//! Draining a tenant server's stdout/stderr into the agent's log sink.

use crate::log_sink::LogSink;
use std::sync::Arc;
use tokio::io::BufReader;
use tracing::warn;

/// Longest line kept whole; a longer one is shipped in pieces of this size.
const MAX_LOG_LINE: u64 = 64 * 1024;

/// Ship `pipe`'s lines to the sink until the server closes it. Must keep reading whatever the
/// server writes: a reader that stops leaves the pipe to fill, and the server then blocks on its
/// next log write — hung, though alive. So bytes that aren't UTF-8 are shipped lossily (they used
/// to end the reader), and a line with no newline is cut at [`MAX_LOG_LINE`] rather than buffered
/// without bound.
pub(super) async fn drain_lines<R: tokio::io::AsyncRead + Unpin>(
    pipe: R,
    sink: Arc<LogSink>,
    server: String,
    stream: &'static str,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader).take(MAX_LOG_LINE).read_until(b'\n', &mut buf).await {
            Ok(0) => return,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                sink.push(&server, stream, line).await;
            }
            Err(e) => {
                warn!(server = %server, stream, error = %e, "server log pipe failed");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn drained(bytes: &[u8]) -> Vec<String> {
        let (mut w, r) = tokio::io::duplex(1 << 20);
        w.write_all(bytes).await.unwrap();
        drop(w);
        let sink = Arc::new(LogSink::new());
        drain_lines(r, sink.clone(), "app".into(), "stdout").await;
        sink.get_logs(usize::MAX).await.into_iter().map(|l| l.line).collect()
    }

    /// Bytes that aren't UTF-8 must not stop the reader: the lines after them still arrive.
    #[tokio::test]
    async fn invalid_utf8_does_not_stop_the_reader() {
        let lines = drained(b"one\n\xff\xfe bad\r\nthree\n").await;
        assert_eq!(lines, vec!["one", "\u{fffd}\u{fffd} bad", "three"]);
    }

    /// A line with no newline is cut into pieces, not buffered without bound.
    #[tokio::test]
    async fn an_endless_line_is_cut() {
        let long = vec![b'x'; MAX_LOG_LINE as usize * 2 + 10];
        let lines = drained(&long).await;
        let lens: Vec<usize> = lines.iter().map(String::len).collect();
        assert_eq!(lens, vec![MAX_LOG_LINE as usize, MAX_LOG_LINE as usize, 10]);
    }
}
