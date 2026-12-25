//! The body of the edge's deliver call: a line of JSON that says whose copy it is, then the message.
//! The line is read on its own, so that a mailbox's copy waits for a mailbox's place, an app's for
//! an app's. An app's message is then read whole ([`Rest::read`]). A mailbox's never is: a mail VM
//! may take as long over it as a try lasts, and as many can be at it as there are places, so it is
//! passed on in pieces ([`Message`]).

use super::edge::MAX_EDGE_BODY;
use axum::body::{Body, Bytes, HttpBody};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_inbound::{DeliverMeta, MAX_INBOUND_MESSAGE_BYTES};
use sha2::{Digest, Sha256};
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

    /// The message, to be passed on in pieces, if it turns out to be the one that `sha256` names.
    pub(super) fn message(self, sha256: &str) -> Message {
        let all = self.body.size_hint().exact();
        Message {
            size: all.map(|n| n.saturating_add(self.begun.len() as u64)),
            rest: self,
            read: 0,
            hash: Sha256::new(),
            sha256: sha256.into(),
            state: State::Reading,
        }
    }

    /// `answer`, once the edge has said all: one that comes before is lost with the connection.
    pub(super) async fn unread(mut self, answer: Response) -> Response {
        let all = async { while let Ok(Some(_)) = next(&mut self.body).await {} };
        let _ = timeout(BODY_READ, all).await;
        answer
    }
}

/// A mailbox's message on its way through: what is held of it is the piece read last.
pub struct Message {
    rest: Rest,
    /// As the edge promised it.
    size: Option<u64>,
    read: u64,
    hash: Sha256,
    sha256: String,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Reading,
    /// All of it was read, and it is the right one.
    Whole,
    Broken(Broken),
}

/// Why there is no more of a message, though it isn't whole. The edge's fault, and no VM's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Broken {
    /// Cut short, too long, or not the one it was said to be.
    Bad,
    Stalled,
}

impl Message {
    /// Its length; the largest there may be if the edge didn't say.
    pub fn size(&self) -> u64 {
        self.size.unwrap_or(MAX_INBOUND_MESSAGE_BYTES)
    }

    /// The next piece. `None` once it was all, and the message is the right one: only then may
    /// anybody be told that it is over.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Broken> {
        match self.state {
            State::Reading => {}
            State::Whole => return Ok(None),
            State::Broken(why) => return Err(why),
        }
        let piece = match self.piece().await {
            Ok(Some(piece)) => return Ok(Some(piece)),
            end => end,
        };
        self.state = match piece {
            Err(why) => State::Broken(why),
            Ok(_) if format!("{:x}", self.hash.clone().finalize()) == self.sha256 => State::Whole,
            Ok(_) => State::Broken(Broken::Bad),
        };
        match self.state {
            State::Broken(why) => Err(why),
            _ => Ok(None),
        }
    }

    async fn piece(&mut self) -> Result<Option<Bytes>, Broken> {
        if self.size() > MAX_INBOUND_MESSAGE_BYTES {
            return Err(Broken::Bad);
        }
        let mut piece = std::mem::take(&mut self.rest.begun);
        while piece.is_empty() {
            let next = timeout(BODY_READ, next(&mut self.rest.body)).await;
            match next.map_err(|_| Broken::Stalled)? {
                Ok(Some(data)) => piece = data,
                Ok(None) => return Ok(None),
                Err(_) => return Err(Broken::Bad),
            }
        }
        self.read += piece.len() as u64;
        if self.read > MAX_INBOUND_MESSAGE_BYTES {
            return Err(Broken::Bad);
        }
        self.hash.update(&piece);
        Ok(Some(piece))
    }

    /// What to say to an edge that broke it off.
    pub(super) fn broken(&self) -> Option<Response> {
        match self.state {
            State::Broken(Broken::Bad) => Some(bad()),
            State::Broken(Broken::Stalled) => Some(stalled()),
            State::Reading | State::Whole => None,
        }
    }

    /// As [`Rest::unread`], for what is left of it.
    pub(super) async fn unread(self, answer: Response) -> Response {
        match self.state {
            State::Reading => self.rest.unread(answer).await,
            State::Whole | State::Broken(_) => answer,
        }
    }

    /// `answer`, unless the message isn't the right one. A VM that ended the try before it had all, or
    /// a line that can't be sent, would hide that each time, and the edge would offer it for ever.
    pub(super) async fn checked(mut self, answer: Response) -> Response {
        let all = async { while let Ok(Some(_)) = self.next().await {} };
        let _ = timeout(BODY_READ, all).await;
        match self.state {
            State::Broken(Broken::Bad) => bad(),
            _ => answer,
        }
    }

    /// One that is in memory, for tests of who passes it on.
    #[cfg(any(test, feature = "test-support"))]
    pub fn whole(message: &[u8]) -> Self {
        let rest = Rest {
            begun: Bytes::new(),
            body: Body::from(message.to_vec()),
        };
        rest.message(&jkbase_common::mail_inbound::sha256_hex(message))
    }
}
