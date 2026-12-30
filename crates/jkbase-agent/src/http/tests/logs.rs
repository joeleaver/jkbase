//! The host's question for new log lines, which waits for one.

use super::*;
use jkbase_common::logs::LogsResponse;
use std::time::{Duration, Instant};

async fn ask(addr: SocketAddr, query: String) -> (Vec<String>, Duration) {
    let began = Instant::now();
    let (status, body) = get(addr, None, &format!("/_jkbase/logs?{query}")).await;
    assert_eq!(status, 200);
    let answer: LogsResponse = serde_json::from_str(&body).unwrap();
    assert!(answer.waits);
    let lines = answer.lines.into_iter().map(|l| l.line).collect();
    (lines, began.elapsed())
}

#[tokio::test]
async fn a_question_for_logs_waits_for_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let state = agent_state(dir.path(), supervising(&[]));
    let sink = state.log_sink.clone();
    let boot = sink.boot_id().to_string();
    let addr = serve_state(state, false).await;
    let at_once = Duration::from_millis(900);

    sink.push("web", "stdout", "one".into()).await;
    let (lines, took) = ask(addr, format!("since=0&boot={boot}&wait=20")).await;
    assert_eq!(lines, ["one"]);
    assert!(took < at_once);

    // Nothing new: empty, at the end of the wait.
    let (lines, took) = ask(addr, format!("since=1&boot={boot}&wait=1")).await;
    assert!(
        lines.is_empty() && took >= Duration::from_secs(1),
        "{took:?}"
    );

    // Another boot's cursor, or no wait asked for: the answer comes now.
    for plain in ["since=1&boot=other&wait=20", "since=1"] {
        let (lines, took) = ask(addr, plain.into()).await;
        assert!(lines.is_empty() && took < at_once, "{plain}: {took:?}");
    }

    // A second question ends the first, and the new line answers it.
    let wait = format!("since=1&boot={boot}&wait=20");
    let first = tokio::spawn(ask(addr, wait.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = tokio::spawn(ask(addr, wait));
    let (lines, took) = first.await.unwrap();
    assert!(lines.is_empty() && took < Duration::from_secs(5));
    sink.push("web", "stdout", "two".into()).await;
    let (lines, took) = second.await.unwrap();
    assert_eq!(lines, ["two"]);
    assert!(took < Duration::from_secs(5));
}
