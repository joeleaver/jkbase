//! The body of the edge's deliver call: a line of JSON that says whose copy it is, then the message.
//! The line is read on its own, so that a mailbox's copy waits for a mailbox's place, an app's for
//! an app's, and neither has its message in memory before it has one.

use super::edge::MAX_EDGE_BODY;
use axum::body::{Body, Bytes, HttpBody};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_inbound::{DeliverMeta, MAX_INBOUND_MESSAGE_BYTES};
use std::pin::Pin;
use std::time::Duration;
use tokio::time::timeout;

/// For the line. It comes with the request.
const HEAD_READ: Duration = Duration::from_secs(5);
/// How long the message may take to arrive: 25 MiB over a local socket takes well under a second, so
/// this only ever cuts a stalled (or hostile) edge.
pub(super) const BODY_READ: Duration = Duration::from_secs(30);

/// The message, still to be read.
pub(super) struct Rest {
    begun: Bytes,
    body: Body,
}

/// Its next bytes; `None` at its end.
async fn next(body: &mut Body) -> Result<Option<Bytes>, axum::Error> {
    loop {
        let frame = std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await;
        match frame.transpose()?.map(|f| f.into_data()) {
            Some(Ok(data)) => return Ok(Some(data)),
            Some(Err(_)) => {} // trailers
            None => return Ok(None),
        }
    }
}

fn stalled() -> Response {
    super::inbound::retry("body read timed out")
}

fn bad() -> Response {
    StatusCode::BAD_REQUEST.into_response()
}

/// The first line, or the answer to a request without one.
pub(super) async fn head(mut body: Body) -> Result<(DeliverMeta, Rest), Response> {
    let read = async {
        let mut head = Vec::new();
        while let Some(data) = next(&mut body).await.map_err(|_| bad())? {
            let room = MAX_EDGE_BODY.saturating_sub(head.len());
            if let Some(end) = data.iter().take(room).position(|&b| b == b'\n') {
                head.extend_from_slice(&data[..end]);
                return Ok((head, data.slice(end + 1..)));
            }
            if data.len() >= room {
                break;
            }
            head.extend_from_slice(&data);
        }
        Err(bad())
    };
    let (head, begun) = timeout(HEAD_READ, read).await.map_err(|_| stalled())??;
    let meta = serde_json::from_slice(&head).map_err(|_| bad())?;
    Ok((meta, Rest { begun, body }))
}

impl Rest {
    /// The message, if it is the one that `sha256` names.
    pub(super) async fn read(mut self, sha256: &str, within: Duration) -> Result<Bytes, Response> {
        const MOST: usize = MAX_INBOUND_MESSAGE_BYTES as usize;
        let read = async {
            let said = self.body.size_hint().lower().min(MOST as u64) as usize;
            let mut message = Vec::with_capacity(self.begun.len() + said);
            message.extend_from_slice(&self.begun);
            while let Some(data) = next(&mut self.body).await.map_err(|_| bad())? {
                if message.len() + data.len() > MOST {
                    return Err(bad());
                }
                message.extend_from_slice(&data);
            }
            Ok(Bytes::from(message))
        };
        let read = timeout(within.min(BODY_READ), read).await;
        let message = read.map_err(|_| stalled())??;
        if message.len() > MOST {
            return Err(bad());
        }
        let (m, sha256) = (message.clone(), sha256.to_string());
        let same = move || jkbase_common::mail_inbound::sha256_hex(&m) == sha256;
        match tokio::task::spawn_blocking(same).await {
            Ok(true) => Ok(message),
            Ok(false) => Err(bad()),
            Err(_) => Err(super::inbound::retry("hash task failed")),
        }
    }

    /// `answer`, once the edge has said all: one that comes before is lost with the connection.
    pub(super) async fn unread(mut self, answer: Response) -> Response {
        let all = async { while let Ok(Some(_)) = next(&mut self.body).await {} };
        let _ = timeout(BODY_READ, all).await;
        answer
    }
}
