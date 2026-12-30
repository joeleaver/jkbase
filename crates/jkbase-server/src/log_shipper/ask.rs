//! One question to one agent, and what the host takes of the answer.

use super::Cursor;
use anyhow::{Context, Result};
use http_body_util::BodyExt;
use jkbase_common::logs::{LOGS_ANSWER_MAX, LOGS_WAIT, LogLine, LogsResponse};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::Instant;

/// Connecting, and the whole of a question that somebody waits for.
pub(super) const WITHIN: Duration = Duration::from_secs(3);

/// The whole of any other: the agent may wait for a line, or have much to write out before its first
/// byte.
pub(super) const PATIENT: Duration = WITHIN.saturating_add(LOGS_WAIT);

/// How far the host reads for the end of a line that is longer than it takes. An agent from before
/// egress rows were bounded can have one with a host name and a method that each fill the 128 MiB a
/// function has. Neither can hold a character that JSON escapes.
const LONGEST_LINE: usize = 257 * 1024 * 1024;

/// How much of such a line the host reads in a second: a guest can send without an end, and faster than
/// the host should look at it.
const LONG_LINE_RATE: usize = 64 * 1024 * 1024;

/// What a piece of it counts for at least: one of a byte costs the host as much work.
const LEAST_FRAME: usize = 1024;

/// After how many bytes more of such a line the host looks whether it has all of it, and how long it may
/// be shortened. Looking reads all that is kept again, which a guest that sends byte by byte would
/// otherwise have the host do for each.
const LOOK: usize = 64 * 1024;

/// How much is kept of what stands between two quotes in such a line, and what follows it then. No host
/// name that leads anywhere is as long, and none has a character of the mark.
const KEPT: usize = 1000;
const SHORTENED: &str = "…(shortened)";

#[derive(Debug)]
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
/// Whatever the guest does, this ends `within` that time, keeps at most twice [`LOGS_ANSWER_MAX`] and a
/// frame of it, and leaves no connection behind, also if it is dropped.
pub(super) async fn ask(
    addr: &str,
    cursor: Option<&Cursor>,
    wait: bool,
    within: Duration,
) -> Result<Answer> {
    let since = cursor.map_or(0, |c| c.seq);
    let mut path = format!("/_jkbase/logs?since={since}");
    if let Some(c) = cursor.filter(|_| wait) {
        path += &format!("&boot={}&wait={}", c.boot_id, LOGS_WAIT.as_secs());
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
        if let Some(answer) = first_lines(&read) {
            return Ok(answer);
        }
        // One line longer than all the host takes. Read on to its end, which has its `seq`: no question
        // would get past it without.
        let mut short = Shortener::default();
        short.feed(&read);
        drop(read);
        let (began, mut more, mut unseen) = (Instant::now(), 0, LOOK);
        loop {
            if unseen >= LOOK {
                if let Some(mut answer) = first_lines(&short.out) {
                    // Those after it are shortened too, and needn't be.
                    answer.lines.truncate(1);
                    return Ok(answer);
                }
                anyhow::ensure!(short.out.len() <= LOOK, "not a line of an agent");
                unseen = 0;
            }
            anyhow::ensure!(more <= LONGEST_LINE, "an endless line");
            let Some(frame) = body.frame().await else {
                anyhow::ensure!(unseen > 0, "an answer without an end");
                unseen = LOOK;
                continue;
            };
            let frame = frame?;
            let bytes = frame.data_ref().map_or(&[][..], |d| d);
            short.feed(bytes);
            more += bytes.len().max(LEAST_FRAME);
            unseen += bytes.len();
            let due = Duration::from_secs_f64(more as f64 / LONG_LINE_RATE as f64);
            tokio::time::sleep_until(began + due).await;
        }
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
    let mut at = body.windows(LINES.len()).take(4096);
    let at = at.position(|w| w == LINES)?;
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

/// JSON as it comes, with only the beginning of whatever is long between two quotes. What an egress row
/// says stands in quotes inside a string, so it stays a row, with all its fields.
#[derive(Default)]
struct Shortener {
    out: Vec<u8>,
    /// How many bytes came since the last quote, and since the last quote or backslash.
    run: usize,
    plain: usize,
    /// The rest up to the next quote is left out.
    cut: bool,
    /// The backslashes just left out: they belong to the quote, if one is next. Counted by fours: that
    /// many are one of the text in a row's own string, and as good as none to the quote.
    slashes: usize,
}

impl Shortener {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.cut && b != b'"' {
                let slash = b == b'\\';
                self.slashes = if slash { (self.slashes + 1) % 4 } else { 0 };
                continue;
            }
            if std::mem::take(&mut self.cut) {
                self.out.resize(self.out.len() + self.slashes, b'\\');
            }
            self.out.push(b);
            self.run = if b == b'"' { 0 } else { self.run + 1 };
            let plain = b != b'"' && b != b'\\';
            self.plain = if plain { self.plain + 1 } else { 0 };
            // Not inside a character, nor an escape: `\\u1234` is the longest.
            if self.run >= KEPT && self.plain > 5 && b.is_ascii() {
                self.out.extend_from_slice(SHORTENED.as_bytes());
                (self.cut, self.slashes) = (true, 0);
            }
        }
    }
}
