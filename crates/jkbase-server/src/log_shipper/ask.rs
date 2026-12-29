//! One question to one agent, and what the host takes of the answer.

use super::Cursor;
use anyhow::{Context, Result};
use http_body_util::BodyExt;
use jkbase_common::logs::{LOGS_ANSWER_MAX, LOGS_WAIT, LogLine, LogsResponse};
use serde::Deserialize;
use std::time::Duration;

/// Connecting, and the whole of a question that doesn't wait. One that does has [`LOGS_WAIT`] more.
const WITHIN: Duration = Duration::from_secs(3);

pub(super) struct Answer {
    pub(super) boot_id: String,
    pub(super) lines: Vec<LogLine>,
    /// See [`LogsResponse::waits`].
    pub(super) waits: bool,
    /// There was more than [`LOGS_ANSWER_MAX`]: these are the first lines of it.
    pub(super) cut: bool,
}

/// Ask the agent at `addr` directly — never through the public proxy, which refuses `/_jkbase/`;
/// unstamped, so the agent's edge fence admits it. With `wait` it may take its time until there is
/// a line past the `cursor`.
///
/// Whatever the guest does, this ends in time, takes at most [`LOGS_ANSWER_MAX`] and a frame, and
/// leaves no connection behind, also if it is dropped.
pub(super) async fn ask(addr: &str, cursor: Option<&Cursor>, wait: bool) -> Result<Answer> {
    let since = cursor.map_or(0, |c| c.seq);
    let mut path = format!("/_jkbase/logs?since={since}");
    let mut within = WITHIN;
    if let Some(c) = cursor.filter(|_| wait) {
        path += &format!("&boot={}&wait={}", c.boot_id, LOGS_WAIT.as_secs());
        within += LOGS_WAIT;
    }
    let asked = tokio::time::timeout(within, async {
        let connect = tokio::net::TcpStream::connect(addr);
        let stream = tokio::time::timeout(WITHIN, connect).await??;
        let io = hyper_util::rt::TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
        // Ends with this question.
        let mut connection = tokio::task::JoinSet::new();
        connection.spawn(conn);

        let req = hyper::Request::builder()
            .uri(format!("http://{addr}{path}"))
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())?;
        let mut body = sender.send_request(req).await?.into_body();
        let mut read = Vec::new();
        while read.len() <= LOGS_ANSWER_MAX {
            match body.frame().await {
                Some(frame) => read.extend_from_slice(frame?.data_ref().map_or(&[][..], |d| d)),
                None => return parse(&read),
            }
        }
        first_lines(&read).context("a long answer without a whole line")
    });
    let answer = asked.await.context("no answer in time")??;
    // Kept, written out with every cursor and sent back in a path. An honest one is about 20 long.
    let boot_id = &answer.boot_id;
    let sound = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    if boot_id.is_empty() || boot_id.len() > 64 || !boot_id.bytes().all(sound) {
        anyhow::bail!("not a boot id");
    }
    Ok(answer)
}

fn parse(body: &[u8]) -> Result<Answer> {
    let all: LogsResponse = serde_json::from_slice(body)?;
    Ok(Answer {
        boot_id: all.boot_id,
        lines: all.lines,
        waits: all.waits,
        cut: false,
    })
}

/// The whole lines at the beginning of an answer whose end wasn't read. An agent that has more than
/// the host takes would otherwise never be rid of any.
fn first_lines(body: &[u8]) -> Option<Answer> {
    #[derive(Deserialize)]
    struct Head {
        boot_id: String,
    }
    const LINES: &[u8] = b",\"lines\":[";
    let at = body.windows(LINES.len()).take(256).position(|w| w == LINES)?;
    let head: Head = serde_json::from_slice(&[&body[..at], b"}"].concat()).ok()?;
    let mut rest = &body[at + LINES.len()..];
    let mut lines = Vec::new();
    loop {
        let mut next = serde_json::Deserializer::from_slice(rest).into_iter::<LogLine>();
        let Some(Ok(line)) = next.next() else { break };
        lines.push(line);
        match rest[next.byte_offset()..].strip_prefix(b",") {
            Some(more) => rest = more,
            None => break,
        }
    }
    (!lines.is_empty()).then_some(Answer {
        boot_id: head.boot_id,
        lines,
        waits: false,
        cut: true,
    })
}
