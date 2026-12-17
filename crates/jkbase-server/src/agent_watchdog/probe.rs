//! One bounded `/_jkbase/health` probe of a guest agent, classified by HOW it failed — the first
//! clue in a diagnosis: an unanswered SYN (the agent's accept backlog is full: nothing is calling
//! accept), a refused connect (nothing listening: the agent exited), or a connection that is
//! accepted but never answered (the agent accepts but its handlers are stuck).

use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long one probe may take, connect included. The agent answers health from memory in
/// milliseconds; five seconds is generous for a loaded guest.
pub(crate) const PROBE_BUDGET: Duration = Duration::from_secs(5);

/// The head of the agent's health response is all the probe reads.
const MAX_HEAD: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// `200` within the budget.
    Healthy,
    /// The TCP connect itself didn't complete in the budget (SYN unanswered).
    ConnectTimedOut,
    /// The connect was refused (nothing listening on :80).
    Refused,
    /// Any other connect error.
    ConnectFailed(String),
    /// Connected, but no complete response head within the budget.
    NoAnswer,
    /// Connected and answered, but not `200` (or the connection dropped mid-answer).
    BadAnswer(String),
}

impl ProbeOutcome {
    pub(crate) fn answered(&self) -> bool {
        *self == ProbeOutcome::Healthy
    }
}

impl std::fmt::Display for ProbeOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Healthy => f.write_str("healthy"),
            Self::ConnectTimedOut => f.write_str("connect timed out (SYN unanswered)"),
            Self::Refused => f.write_str("connect refused"),
            Self::ConnectFailed(e) => write!(f, "connect failed: {e}"),
            Self::NoAnswer => f.write_str("connected, no answer"),
            Self::BadAnswer(s) => write!(f, "bad answer: {s}"),
        }
    }
}

/// Probe `ip:port` once within [`PROBE_BUDGET`].
pub(crate) async fn probe(ip: &str, port: u16) -> ProbeOutcome {
    probe_within(ip, port, PROBE_BUDGET).await
}

pub(crate) async fn probe_within(ip: &str, port: u16, budget: Duration) -> ProbeOutcome {
    let deadline = Instant::now() + budget;
    let mut stream =
        match tokio::time::timeout(budget, tokio::net::TcpStream::connect((ip, port))).await {
            Err(_) => return ProbeOutcome::ConnectTimedOut,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return ProbeOutcome::Refused;
            }
            Ok(Err(e)) => return ProbeOutcome::ConnectFailed(e.to_string()),
            Ok(Ok(s)) => s,
        };
    let left = deadline.saturating_duration_since(Instant::now());
    let exchange = async {
        stream
            .write_all(b"GET /_jkbase/health HTTP/1.0\r\nHost: jkbase\r\n\r\n")
            .await
            .map_err(|e| ProbeOutcome::BadAnswer(format!("write: {e}")))?;
        let mut head = Vec::with_capacity(MAX_HEAD);
        let mut buf = [0u8; 256];
        // Read only until the status line is complete: the body (and its size) doesn't matter.
        while !head.contains(&b'\n') && head.len() < MAX_HEAD {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|e| ProbeOutcome::BadAnswer(format!("read: {e}")))?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        Ok::<_, ProbeOutcome>(head)
    };
    let head = match tokio::time::timeout(left, exchange).await {
        Err(_) => return ProbeOutcome::NoAnswer,
        Ok(Err(outcome)) => return outcome,
        Ok(Ok(head)) => head,
    };
    let line = String::from_utf8_lossy(&head);
    let status = line.lines().next().unwrap_or_default();
    let mut parts = status.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(v), Some("200")) if v.starts_with("HTTP/1.") => ProbeOutcome::Healthy,
        _ if head.is_empty() => ProbeOutcome::BadAnswer("closed without answering".into()),
        // Guest-written bytes: escaped, so they can't forge or rewrite host log lines.
        _ => ProbeOutcome::BadAnswer(status.chars().take(80).collect::<String>().escape_debug().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn serve_once(reply: &'static [u8]) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(reply).await;
        });
        port
    }

    #[tokio::test]
    async fn a_200_is_healthy() {
        let port = serve_once(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
        assert_eq!(probe("127.0.0.1", port).await, ProbeOutcome::Healthy);
    }

    #[tokio::test]
    async fn a_non_200_is_a_bad_answer() {
        let port = serve_once(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        assert!(matches!(probe("127.0.0.1", port).await, ProbeOutcome::BadAnswer(s) if s.contains("503")));
    }

    #[tokio::test]
    async fn nothing_listening_is_refused() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert_eq!(probe("127.0.0.1", port).await, ProbeOutcome::Refused);
    }

    /// The agent's accept loop is stuck: the kernel completes the handshake from the backlog, but
    /// nobody ever reads — the probe must give up within its budget, not hang.
    #[tokio::test]
    async fn accepted_but_never_answered_is_no_answer() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let t0 = Instant::now();
        let out = probe_within("127.0.0.1", port, Duration::from_millis(300)).await;
        assert_eq!(out, ProbeOutcome::NoAnswer);
        assert!(t0.elapsed() < Duration::from_secs(2));
        drop(l);
    }

    #[tokio::test]
    async fn a_silent_close_is_a_bad_answer() {
        let port = serve_once(b"").await;
        assert!(matches!(probe("127.0.0.1", port).await, ProbeOutcome::BadAnswer(_)));
    }
}

#[cfg(test)]
mod host_shape_tests {
    use crate::agent_client::tests::{assert_host_shaped, recording_agent};

    #[tokio::test]
    async fn the_watchdog_probe_reaches_health_directly_unstamped() {
        let (addr, seen) = recording_agent().await;
        let sa: std::net::SocketAddr = addr.parse().unwrap();
        let out = super::probe(&sa.ip().to_string(), sa.port()).await;
        assert!(matches!(out, super::ProbeOutcome::Healthy), "{out}");
        assert_host_shaped(&seen.lock().unwrap(), &["/_jkbase/health"]);
    }
}
