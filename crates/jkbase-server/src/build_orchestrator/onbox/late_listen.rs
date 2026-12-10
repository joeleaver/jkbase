//! Cold start: an app that binds its port seconds after the VM (and its agent) are up.

use super::*;

/// The 2026-12-10 incident, end to end on a real microVM: the app sleeps 5 s before it listens.
/// Like the host's `wait_for_agent`, wait only until the agent's :80 accepts, then send exactly
/// ONE request — no retry loop. It must come back 200 from the app (the agent held it until the
/// app bound), not the 502 "server not available" it used to get.
///
///   tools/dev test first_request_after_cold_boot_waits_for_a_late_listening_app
#[tokio::test]
#[ignore = "full pipeline: needs KVM + root + bun.ext4 + baselayers + musl agent"]
async fn first_request_after_cold_boot_waits_for_a_late_listening_app() {
    let Some(fx) = bun_pipeline_build("latelisten", 1, Workload::LateListen).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let guest_ip = "172.30.8.2";
    let (agent_up, response) = boot_layered_then(
        &fx,
        &store_dir,
        &agent_bin,
        "latel",
        "172.30.8.1",
        guest_ip,
        "AA:FC:00:00:30:82",
        first_request_once_agent_is_up(guest_ip),
    )
    .await;
    let _ = std::fs::remove_dir_all(&fx.staged);
    let (head, body, took) = response.expect("the agent should answer the first request");
    let status = head.lines().next().unwrap_or_default().to_string();
    println!(
        "agent up after {agent_up:?}; first request answered in {took:?}: {status:?} {body:?}"
    );
    assert!(
        status.contains(" 200 "),
        "first request after cold boot must be served, got {status:?} {body:?}"
    );
    assert_eq!(body, "ok");
    // Proves the request really raced the app: it was held for (most of) the app's 5 s sleep.
    assert!(
        took >= Duration::from_secs(2),
        "the request didn't overlap the app's startup ({took:?}), so it proves nothing"
    );
}

/// Wait (≤ 60 s) for the agent's :80 to accept, as the host's `wait_for_agent` does, then send
/// one `GET /` and read the whole response. Returns how long the agent took to come up, and the
/// response head, trimmed body and how long that single request took.
async fn first_request_once_agent_is_up(
    ip: &str,
) -> (Duration, Option<(String, String, Duration)>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let t0 = std::time::Instant::now();
    loop {
        if let Ok(s) = tokio::net::TcpStream::connect((ip, 80)).await {
            drop(s);
            break;
        }
        if t0.elapsed() > Duration::from_secs(60) {
            return (t0.elapsed(), None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let agent_up = t0.elapsed();
    let t1 = std::time::Instant::now();
    let once = async {
        let mut s = tokio::net::TcpStream::connect((ip, 80)).await.ok()?;
        s.write_all(b"GET / HTTP/1.0\r\nHost: jkbase\r\n\r\n")
            .await
            .ok()?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.ok()?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (head, body) = text.split_once("\r\n\r\n")?;
        Some((head.to_string(), body.trim().to_string(), t1.elapsed()))
    };
    let res = tokio::time::timeout(Duration::from_secs(60), once)
        .await
        .ok()
        .flatten();
    (agent_up, res)
}
