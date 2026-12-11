//! The 2026-12-11 pimble outage: the agent stopped accepting while the VM stayed up.
//!
//! The agent logs a failed client connection (`connection error`) to its stdout, which is the
//! guest's serial console, and the console drains slowly. This floods it with such failures on a
//! real microVM and checks the agent still answers `/_jkbase/health` within the host's own probe
//! budget throughout. Before the fix the agent's workers queued on the console, tasks piled up
//! holding their sockets, `accept` hit EMFILE and PID 1 exited: a kernel panic.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long the flood runs, and how often the agent's health is sampled while it does.
const FLOOD_FOR: Duration = Duration::from_secs(240);
const ABORTS_PER_SAMPLE: usize = 200;

///   tools/dev test agent_keeps_accepting_under_a_console_log_flood
#[tokio::test]
#[ignore = "full pipeline: needs KVM + root + bun.ext4 + baselayers + musl agent"]
async fn agent_keeps_accepting_under_a_console_log_flood() {
    let Some(fx) = bun_pipeline_build("conflood", 1, Workload::OfflineNoDep).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let guest_ip = "172.30.9.2";
    let console = fx.data.join("cflood-run/cflood/console.log");
    let outcome = boot_layered_then(
        &fx,
        &store_dir,
        &agent_bin,
        "cflood",
        "172.30.9.1",
        guest_ip,
        "AA:FC:00:00:30:92",
        flood_and_watch(guest_ip, &console),
    )
    .await;
    let _ = std::fs::remove_dir_all(&fx.staged);
    let (aborts, failure) = outcome;
    let console_len = std::fs::metadata(&console).map(|m| m.len()).unwrap_or(0);
    println!("{aborts} aborted connections; console.log is {console_len} bytes");
    if let Some(why) = failure {
        panic!("agent stopped answering after {aborts} aborted connections: {why}");
    }
}

/// Wait for the agent, then abort connections mid-request in a loop, sampling `/_jkbase/health`
/// every [`ABORTS_PER_SAMPLE`]. Returns the number of aborts sent and the first failure, if any.
async fn flood_and_watch(ip: &str, console: &Path) -> (usize, Option<String>) {
    let t0 = std::time::Instant::now();
    while health(ip).await.is_err() {
        if t0.elapsed() > Duration::from_secs(60) {
            return (0, Some("agent never came up".into()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let start = std::time::Instant::now();
    let mut aborts = 0usize;
    while start.elapsed() < FLOOD_FOR {
        for _ in 0..ABORTS_PER_SAMPLE {
            // A request head cut off by a reset: one `connection error` console line each.
            // (pimble's console was full of the same line for clean hang-ups, which the agent now
            // logs at debug.) The reset also spares the host a TIME_WAIT per connection — a
            // fast agent otherwise exhausts the host's ephemeral ports before the flood ends.
            if let Ok(Ok(mut s)) = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect((ip, 80)),
            )
            .await
            {
                let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: jkbase\r\n").await;
                let _ = socket2::SockRef::from(&s).set_linger(Some(Duration::ZERO));
                aborts += 1;
            }
        }
        if let Err(e) = health(ip).await {
            let failed_after = start.elapsed();
            // Tell a wedged agent from a dead one from a gone guest: wait, then look again.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let again = health(ip).await;
            let ping = tokio::process::Command::new("ping")
                .args(["-c", "2", "-W", "1", ip])
                .output()
                .await
                .map(|o| o.status.success())
                .unwrap_or(false);
            let len = std::fs::metadata(console).map(|m| m.len()).unwrap_or(0);
            return (
                aborts,
                Some(format!(
                    "{e} (after {failed_after:?}; 5 s later: {again:?}; guest pings: {ping}; \
                     console.log {len} bytes)"
                )),
            );
        }
    }
    (aborts, None)
}

/// One `/_jkbase/health` round trip, bounded like the host's own probe.
async fn health(ip: &str) -> Result<(), String> {
    let once = async {
        let mut s = tokio::net::TcpStream::connect((ip, 80))
            .await
            .map_err(|e| format!("connect: {e}"))?;
        s.write_all(b"GET /_jkbase/health HTTP/1.0\r\nHost: jkbase\r\n\r\n")
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf)
            .await
            .map_err(|e| format!("read: {e}"))?;
        if buf.starts_with(b"HTTP/1.1 200") || buf.starts_with(b"HTTP/1.0 200") {
            Ok(())
        } else {
            Err(format!("status: {:?}", String::from_utf8_lossy(&buf[..buf.len().min(40)])))
        }
    };
    tokio::time::timeout(Duration::from_secs(5), once)
        .await
        .map_err(|_| "health timed out after 5 s".to_string())?
}
