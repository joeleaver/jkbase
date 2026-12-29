//! The health check for the data disk, through the agent's real request handler and its fences.

use super::*;
use crate::disk_check::tests::counting;
use crate::serve::{accept_forever, tests::own_non_loopback_v4};
use jkbase_common::disk_check::DiskAnswer;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn with_disk(dir: &Path) -> (AgentState, Arc<AtomicUsize>) {
    let (check, begun) = counting();
    let mut state = agent_state(dir, supervising(&[]));
    state.disk = check;
    (state, begun)
}

/// What an agent from before the check answers, byte for byte.
fn as_ever(dir: &Path) -> String {
    let (dir, pid) = (dir.display(), std::process::id());
    format!(
        r#"{{
  "agent_protocol": 1,
  "functions_dir": "{dir}/_functions",
  "functions_dir_exists": false,
  "functions_loaded": [],
  "pid": {pid},
  "serve_dir": "{dir}",
  "servers": [],
  "status": "ok"
}}"#
    )
}

#[tokio::test]
async fn unasked_or_without_a_disk_the_answer_is_as_ever() {
    let dir = tempfile::tempdir().unwrap();
    let (state, begun) = with_disk(dir.path());
    let addr = serve_state(state, false).await;
    for path in ["", "?", "?x=1", "?disks=1"] {
        let answer = get(addr, None, &format!("/_jkbase/health{path}")).await;
        assert_eq!(answer, (200, as_ever(dir.path())), "{path}");
    }
    // Only a GET asks.
    for method in ["POST", "HEAD"] {
        let status = call(addr, method, "/_jkbase/health?disk=1", &[]).await;
        assert_eq!(status, 200, "{method}");
    }
    assert_eq!(begun.load(Ordering::SeqCst), 0);

    let none = serve_agent_with(dir.path(), None, None, false).await;
    for path in ["", "?disk=1", "?disk=x"] {
        let answer = get(none, None, &format!("/_jkbase/health{path}")).await;
        assert_eq!(answer, (200, as_ever(dir.path())), "{path}");
    }
}

#[tokio::test]
async fn asked_it_adds_the_disk_and_leaves_no_other_trace() {
    let dir = tempfile::tempdir().unwrap();
    let (state, begun) = with_disk(dir.path());
    let addr = serve_state(state, false).await;
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = get(addr, None, "/_jkbase/health?disk=7").await;
        assert_eq!(status, 200);
        let mut body: serde_json::Value = serde_json::from_str(&body).unwrap();
        let disk = body.as_object_mut().unwrap().remove("disk").unwrap();
        assert_eq!(
            body,
            serde_json::from_str::<serde_json::Value>(&as_ever(dir.path())).unwrap()
        );
        let disk: DiskAnswer = serde_json::from_value(disk).unwrap();
        if disk
            .last
            .is_some_and(|l| l.number == 7 && l.error.is_none())
        {
            break;
        }
        assert!(Instant::now() < until);
    }
    assert_eq!(begun.load(Ordering::SeqCst), 1);
    let (status, body) = get(addr, None, "/_jkbase/health?disk=x").await;
    assert_eq!(
        (status, body.as_str()),
        (400, "disk= takes one whole number\n")
    );
    // Nothing for the project's log, which would be the one trace the host could count as life.
    let (_, logs) = get(addr, None, "/_jkbase/logs?since=0").await;
    assert!(logs.contains(r#""lines":[]"#), "{logs}");
}

/// Else a guest could have its number done before the host asks. Through the agent's own accept
/// loop, which tells the guest from the host, over loopback and each address of this machine.
#[tokio::test]
async fn neither_the_guest_nor_the_edge_moves_the_number() {
    let dir = tempfile::tempdir().unwrap();
    let (state, begun) = with_disk(dir.path());
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(accept_forever(listener, Arc::new(state)));
    let mut own = own_non_loopback_v4();
    own.extend([[127, 0, 0, 1], [127, 0, 0, 2]].map(std::net::IpAddr::from));
    for ip in own {
        let addr = SocketAddr::new(ip, port);
        for path in [
            "/_jkbase/health?disk=7",
            "http://10.0.0.2/_jkbase/health?disk=7",
        ] {
            let status = call(addr, "GET", path, &[("host", "10.0.0.2")]).await;
            assert_eq!(status, 404, "{path} over {ip}");
        }
    }

    let (state, forwarded) = with_disk(dir.path());
    let host = serve_state(state, false).await;
    for stamp in jkbase_common::EDGE_STAMPED_HEADERS {
        let status = call(host, "GET", "/_jkbase/health?disk=7", &[(stamp, "x")]).await;
        assert_eq!(status, 404, "{stamp}");
    }
    for writes in [begun, forwarded] {
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }
}
