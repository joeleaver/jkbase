//! Host → guest-agent calls over the runtime bridge: liveness and protocol probes, the post-restore
//! sync and clock re-sync, and waiting for a freshly booted agent to answer.
//!
//! Every call connects to the VM directly — never through the public proxy, which refuses the
//! `/_jkbase/` namespace — and carries none of [`jkbase_common::EDGE_STAMPED_HEADERS`], on which
//! the agent refuses its control endpoints.

use anyhow::Result;
use std::time::Duration;
use tracing::info;

/// The port the guest agent serves its control endpoints (and tenant HTTP) on.
pub(crate) const AGENT_PORT: u16 = 80;

pub(crate) fn agent_addr(ip: &str) -> String {
    // A test's agent can't have port 80: its address comes with one.
    #[cfg(test)]
    if ip.contains(':') {
        return ip.to_string();
    }
    format!("{ip}:{AGENT_PORT}")
}

/// One request to the agent at `addr` (`ip:port`) for `path`: connect, send, return the response
/// head. Unbounded — every caller wraps it in its own timeout.
async fn agent_call(
    addr: &str,
    method: hyper::Method,
    path: &str,
) -> Option<hyper::Response<hyper::body::Incoming>> {
    let stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.ok()?;
    tokio::spawn(conn);
    let req = hyper::Request::builder()
        .method(method)
        .uri(format!("http://{addr}{path}"))
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .ok()?;
    sender.send_request(req).await.ok()
}

/// Application-level liveness probe. Returns true only if the agent answers HTTP
/// within the budget. A wedged agent (kernel up, userspace stuck) completes the
/// TCP handshake but never answers, so a bare TCP connect is NOT sufficient — we
/// must hit `/_jkbase/health` and bound it with a timeout.
pub(crate) async fn agent_alive(ip: &str) -> bool {
    agent_alive_at(&agent_addr(ip)).await
}

async fn agent_alive_at(addr: &str) -> bool {
    let probe = async {
        let resp = agent_call(addr, hyper::Method::GET, "/_jkbase/health").await?;
        Some(resp.status().is_success())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), probe).await,
        Ok(Some(true))
    )
}

/// The agent's whole health answer. `None` if there is none in time, or it isn't JSON of a sane
/// size: it is the guest's.
pub(crate) async fn agent_health(ip: &str) -> Option<serde_json::Value> {
    use http_body_util::BodyExt;
    let addr = format!("{ip}:{AGENT_PORT}");
    let probe = async {
        let resp = agent_call(&addr, hyper::Method::GET, "/_jkbase/health").await?;
        let body = http_body_util::Limited::new(resp.into_body(), 64 * 1024);
        serde_json::from_slice(&body.collect().await.ok()?.to_bytes()).ok()
    };
    tokio::time::timeout(Duration::from_secs(2), probe)
        .await
        .ok()?
}

/// The agent's reported protocol version from the `X-Jkbase-Agent-Proto` header on
/// `/_jkbase/health`. `None` if unreachable OR the header is absent/unparseable — a
/// pre-versioning agent (every survivor during this rollout), which the caller treats as
/// compatible. See [`jkbase_common::AGENT_PROTOCOL_VERSION`].
pub(crate) async fn agent_protocol_version(ip: &str) -> Option<u32> {
    agent_protocol_version_at(&agent_addr(ip)).await
}

async fn agent_protocol_version_at(addr: &str) -> Option<u32> {
    let probe = async {
        let resp = agent_call(addr, hyper::Method::GET, "/_jkbase/health").await?;
        resp.headers()
            .get(jkbase_common::AGENT_PROTOCOL_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
    };
    tokio::time::timeout(Duration::from_secs(2), probe)
        .await
        .ok()
        .flatten()
}

/// Ask the agent to flush the guest's dirty pages before its VM is stopped. Best-effort and
/// bounded: callers hold the platform lock across it, and a wedged agent whose accept backlog is
/// full leaves the connect's SYN unanswered — unbounded, that held every wake and deploy on the
/// host for the kernel's ~2 min of SYN retries (2026-12-11, pimble's restart).
pub(crate) async fn sync_agent(ip: &str) {
    sync_agent_at(&agent_addr(ip)).await
}

async fn sync_agent_at(addr: &str) {
    let send = agent_call(addr, hyper::Method::GET, "/_jkbase/sync");
    if tokio::time::timeout(SYNC_BUDGET, send).await.is_err() {
        tracing::warn!(
            addr,
            "agent did not answer the pre-stop sync in time; stopping anyway"
        );
    }
}

/// How long a pre-stop sync may take. A guest `sync(2)` of a busy data disk can take seconds.
const SYNC_BUDGET: Duration = Duration::from_secs(10);

/// Ask the agent to step the guest wall clock to its PTP reference now (the agent
/// runs `chronyc makestep`). Used after wake/restore so a restored snapshot — whose
/// clock is frozen at snapshot time — corrects instantly instead of on chrony's
/// next poll. Best-effort and bounded: a clock nudge must never block a wake.
pub(crate) async fn resync_clock_agent(ip: &str) {
    resync_clock_agent_at(&agent_addr(ip)).await
}

async fn resync_clock_agent_at(addr: &str) {
    let send = agent_call(addr, hyper::Method::POST, "/_jkbase/resync-clock");
    let _ = tokio::time::timeout(Duration::from_secs(3), send).await;
}

pub(crate) async fn wait_for_agent(ip: &str) -> Result<()> {
    for i in 0..50 {
        if let Ok(stream) = tokio::net::TcpStream::connect(agent_addr(ip)).await {
            drop(stream);
            info!(ip, attempts = i + 1, "agent is ready");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("agent at {ip} did not become ready within 10 seconds");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A stand-in agent: records each request head and answers `200` with the protocol header.
    pub(crate) async fn recording_agent() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let rec = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let rec = rec.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut head = Vec::new();
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    rec.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&head).into_owned());
                    let body = br#"{"boot_id":"b","lines":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nX-Jkbase-Agent-Proto: 1\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        (addr, seen)
    }

    /// Every recorded head targets `/_jkbase/…` and carries no edge stamp — so the agent's
    /// edge fence lets it through, and it never relies on the public proxy.
    pub(crate) fn assert_host_shaped(heads: &[String], want_paths: &[&str]) {
        assert_eq!(heads.len(), want_paths.len(), "{heads:?}");
        for (head, want) in heads.iter().zip(want_paths) {
            let line = head.lines().next().unwrap_or_default();
            let target = line.split_whitespace().nth(1).unwrap_or_default();
            assert!(target.ends_with(want), "{line} is not {want}");
            for h in head.lines().skip(1) {
                let name = h.split(':').next().unwrap_or_default().to_ascii_lowercase();
                assert!(
                    !jkbase_common::EDGE_STAMPED_HEADERS.contains(&name.as_str()),
                    "host call carries edge stamp {name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn host_agent_calls_reach_the_control_endpoints_unstamped() {
        let (addr, seen) = recording_agent().await;
        assert!(agent_alive_at(&addr).await);
        assert_eq!(agent_protocol_version_at(&addr).await, Some(1));
        sync_agent_at(&addr).await;
        resync_clock_agent_at(&addr).await;
        assert_host_shaped(
            &seen.lock().unwrap(),
            &[
                "/_jkbase/health",
                "/_jkbase/health",
                "/_jkbase/sync",
                "/_jkbase/resync-clock",
            ],
        );
    }
}
