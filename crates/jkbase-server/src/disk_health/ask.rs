//! The question, put to the agent at its VM's address: never through the proxy, whose requests count as
//! use. The answer is the guest's, and hostile: its time and size are bounded, its text is cut and escaped.

use super::judge::Answer;
use crate::agent_client::agent_addr;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use jkbase_common::disk_check::{DISK_ERROR_MAX, DISK_FIELD, DiskAnswer, Finished};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

/// All an answer may take, connect included.
pub(super) const ANSWER_WAIT: Duration = Duration::from_secs(2);
const ANSWER_MAX: usize = 64 * 1024;

pub(super) async fn ask(ip: &str, number: u64) -> Answer {
    let addr = agent_addr(ip);
    let spoke = AtomicBool::new(false);
    let said = tokio::time::timeout(ANSWER_WAIT, body(&addr, number, &spoke)).await;
    match said {
        Ok(Some(body)) => understood(&body, number),
        // It is there, whatever it is that it does.
        _ if spoke.load(Relaxed) => Answer::Odd,
        _ => Answer::Silent,
    }
}

/// The connection lives in here, so that nothing of it outlasts the wait. `spoke` once a head came.
async fn body(addr: &str, number: u64, spoke: &AtomicBool) -> Option<Bytes> {
    let stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.ok()?;
    let path = format!("http://{addr}/_jkbase/health?{DISK_FIELD}={number}");
    let ask = async {
        let req = hyper::Request::get(path).body(Empty::<Bytes>::new()).ok()?;
        let resp = sender.send_request(req).await.ok()?;
        spoke.store(true, Relaxed);
        if resp.status() != hyper::StatusCode::OK {
            return None;
        }
        let body = Limited::new(resp.into_body(), ANSWER_MAX).collect().await;
        Some(body.ok()?.to_bytes())
    };
    tokio::pin!(ask);
    tokio::select! {
        said = &mut ask => said,
        // Closed by the guest; what it sent before that is still to be read.
        _ = conn => ask.await,
    }
}

fn understood(body: &[u8], number: u64) -> Answer {
    #[derive(serde::Deserialize)]
    struct Health {
        disk: Option<serde_json::Value>,
    }
    let Ok(health) = serde_json::from_slice::<Health>(body) else {
        return Answer::Odd;
    };
    let Some(disk) = health.disk else {
        return Answer::NoDisk;
    };
    match serde_json::from_value::<DiskAnswer>(disk) {
        Ok(DiskAnswer { last: Some(l), .. }) if l.number == number => finished(l),
        Ok(_) => Answer::Open,
        Err(_) => Answer::Odd,
    }
}

/// What the end of our number proves. A disk that comes back with an error doesn't hang; an error from
/// before any write says nothing about it.
fn finished(l: Finished) -> Answer {
    match (l.error, l.untried) {
        (None, false) => Answer::Done,
        (Some(error), false) => Answer::Failed(cleaned(&error)),
        (Some(error), true) => Answer::Untried(cleaned(&error)),
        (None, true) => Answer::Odd,
    }
}

/// For the host's log: no control character, nothing that turns a terminal's text around, one line.
fn cleaned(text: &str) -> String {
    let end = text.floor_char_boundary(DISK_ERROR_MAX);
    let escaped: String = text[..end].escape_default().collect();
    escaped.chars().take(2 * DISK_ERROR_MAX).collect()
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
