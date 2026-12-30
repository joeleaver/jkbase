//! One question to one agent, and what the host takes of the answer.

use super::Cursor;
use anyhow::{Context, Result};
use http_body_util::BodyExt;
use jkbase_common::logs::{
    EGRESS_METHOD_MAX, EGRESS_STREAM, LOGS_ANSWER_MAX, LOGS_WAIT, LogLine, LogsResponse,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Connecting, and the whole of a question that doesn't wait. One that does has [`LOGS_WAIT`] more.
const WITHIN: Duration = Duration::from_secs(3);

/// How far the host reads for the end of a line that is longer than it takes. An agent from before the
/// methods in egress rows were bounded can have one that a function made as long as it likes; a VM
/// hasn't the memory to answer with a longer one than this.
const LONGEST_LINE: usize = 64 * 1024 * 1024;

/// What is looked at of such a line's text, and what is kept of it. The host name in an egress row, at
/// most 64 KiB, comes before what is too long.
const LOOKED_AT: usize = 256 * 1024;
const KEPT_CHARS: usize = 1000;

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
/// Whatever the guest does, this ends in time, keeps at most [`LOGS_ANSWER_MAX`] and a frame of it, and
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
        if let Some(answer) = first_lines(&read) {
            return Ok(answer);
        }
        // One line longer than all the host takes. Read on to its end, keeping nothing, or its `seq`
        // would never be known and no question would get past it.
        let mut long = LongLine::begin(&read).context("a long answer that isn't log lines")?;
        let mut left = LONGEST_LINE;
        loop {
            if let Some(answer) = long.whole()? {
                return Ok(answer);
            }
            let frame = body.frame().await.context("an answer without an end")??;
            let bytes = frame.data_ref().map_or(&[][..], |d| d);
            left = left.checked_sub(bytes.len()).context("an endless line")?;
            long.feed(bytes);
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
    let (boot_id, mut rest) = split_boot(body)?;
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
        boot_id,
        lines,
        waits: false,
        cut: true,
    })
}

/// The boot id of an answer whose end wasn't read, and what there is of its lines.
fn split_boot(body: &[u8]) -> Option<(String, &[u8])> {
    #[derive(Deserialize)]
    struct Head {
        boot_id: String,
    }
    let (head, lines) = split_object::<Head>(body, b",\"lines\":[")?;
    Some((head.boot_id, lines))
}

/// A JSON object cut in two at the first `at`: the fields before it, and the rest.
fn split_object<'a, T: DeserializeOwned>(json: &'a [u8], at: &[u8]) -> Option<(T, &'a [u8])> {
    let head = json.windows(at.len()).take(4096).position(|w| w == at)?;
    let fields = serde_json::from_slice(&[&json[..head], b"}"].concat()).ok()?;
    Some((fields, &json[head + at.len()..]))
}

/// A line too long to keep, read to its end for its `seq`.
struct LongLine {
    boot_id: String,
    server: String,
    stream: String,
    /// The beginning of its text.
    text: String,
    /// Whether the next byte of the text is escaped.
    escaped: bool,
    /// What follows the text, once that has ended: the rest of the object, and a little more.
    after: Option<Vec<u8>>,
}

impl LongLine {
    /// From an answer that begins with it, read up to somewhere in its text.
    fn begin(body: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Head {
            server: String,
            stream: String,
        }
        let (boot_id, lines) = split_boot(body)?;
        let (head, text) = split_object::<Head>(lines, b",\"line\":\"")?;
        let mut long = Self {
            boot_id,
            text: shortened(&head.stream, text)?,
            server: head.server,
            stream: head.stream,
            escaped: false,
            after: None,
        };
        long.feed(text);
        Some(long)
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        if self.after.is_none() {
            let end = bytes.iter().position(|b| {
                let ends = *b == b'"' && !self.escaped;
                self.escaped = *b == b'\\' && !self.escaped;
                ends
            });
            let Some(end) = end else { return };
            self.after = Some(Vec::new());
            rest = &bytes[end + 1..];
        }
        if let Some(after) = &mut self.after {
            // Two numbers and their names.
            after.extend(rest.iter().take(256 - after.len().min(256)));
        }
    }

    /// The answer that has this line, shortened, once its end was read.
    fn whole(&mut self) -> Result<Option<Answer>> {
        #[derive(Deserialize)]
        struct Tail {
            timestamp: u64,
            seq: u64,
        }
        let Some(after) = &self.after else {
            return Ok(None);
        };
        let Some(end) = after.iter().position(|b| *b == b'}') else {
            anyhow::ensure!(after.len() < 256, "a long line without an end");
            return Ok(None);
        };
        let fields = after[..=end].strip_prefix(b",").context("not a line")?;
        let tail: Tail = serde_json::from_slice(&[b"{", fields].concat())?;
        let line = LogLine {
            server: std::mem::take(&mut self.server),
            stream: std::mem::take(&mut self.stream),
            line: std::mem::take(&mut self.text),
            timestamp: tail.timestamp,
            seq: tail.seq,
        };
        Ok(Some(Answer {
            boot_id: std::mem::take(&mut self.boot_id),
            lines: vec![line],
            waits: false,
            cut: true,
        }))
    }
}

/// What is kept of a line's `text`, which is a JSON string from after its opening quote. An egress row
/// stays one, and says where the request went: what can be so long in it is only the method.
fn shortened(stream: &str, text: &[u8]) -> Option<String> {
    let text = &text[..text.len().min(LOOKED_AT)];
    // It may end inside a character or an escape (two of `\uXXXX` at most).
    let whole = (0..=12).find_map(|less| {
        let part = &text[..text.len().checked_sub(less)?];
        serde_json::from_slice::<String>(&[b"\"", part, b"\""].concat()).ok()
    })?;
    const METHOD: &str = ",\"method\":\"";
    if stream == EGRESS_STREAM
        && let Some(at) = whole.find(METHOD)
    {
        let method = whole[at + METHOD.len()..].chars().take(EGRESS_METHOD_MAX);
        let method: String = method.collect();
        return Some(format!("{}{METHOD}{method}\"}}", &whole[..at]));
    }
    let kept: String = whole.chars().take(KEPT_CHARS).collect();
    Some(kept + " … (the rest of this line was too long)")
}
