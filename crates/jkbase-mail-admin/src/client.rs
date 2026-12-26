//! One management call: a connection of its own, one request, one bounded answer.

use crate::ops::Op;
use anyhow::anyhow;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use jkbase_common::mailbox::{HOST_ACCOUNT, HTTP_PORT, INTERNAL_DOMAIN};
use serde_json::{Value, json};
use std::future::Future;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// For all of a call, connecting included (§8.2).
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_ANSWER: usize = 1 << 20;
const MAX_HEAD: usize = 64 << 10;
/// The host's end of the bridge: the only address the management account signs in from.
pub(crate) const HOST_ADDRESS: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 1);

/// Opens a connection to one port of one project's mail VM: [`HTTP_PORT`] for a [`Client`],
/// [`LMTP_PORT`](jkbase_common::mailbox::LMTP_PORT) for [`deliver`](crate::deliver).
///
/// **The secret, or a customer's mail, goes out on what this returns**, so an implementation returns
/// a stream only once it has made sure, after connecting, that the other end is that project's
/// current VM (P0-MBX-7).
pub trait Dial: Sync {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn dial(&self) -> impl Future<Output = anyhow::Result<Self::Stream>> + Send;
}

/// Neither holds anything the VM chose, nor what was sent.
#[derive(Debug)]
pub enum Error {
    /// The VM answered in order, and said no to this one thing.
    Refused(String),
    /// No answer, or none that makes sense: whether it was done isn't known.
    Broken(anyhow::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::Broken(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn broken(why: impl std::fmt::Display) -> Error {
    Error::Broken(anyhow!("{why}"))
}

pub struct Client<D> {
    dial: D,
    authorization: HeaderValue,
    patience: Duration,
}

/// The connection's task ends with the call, however that ends.
pub(crate) struct Ends(tokio::task::JoinHandle<()>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<D: Dial> Client<D> {
    pub fn new(dial: D, secret: &str) -> Self {
        let host = format!("{HOST_ACCOUNT}@{INTERNAL_DOMAIN}");
        Self::signed_in(dial, &host, secret, CALL_TIMEOUT)
    }

    /// As whoever `login` is, each call taking `patience` at most.
    pub(crate) fn signed_in(dial: D, login: &str, secret: &str, patience: Duration) -> Self {
        use base64::Engine;
        let login = format!("{login}:{secret}");
        let basic = base64::engine::general_purpose::STANDARD.encode(login);
        let mut authorization =
            HeaderValue::from_str(&format!("Basic {basic}")).expect("base64 is a header value");
        authorization.set_sensitive(true);
        Self {
            dial,
            authorization,
            patience,
        }
    }

    /// The arguments of the answer to `op`.
    pub(crate) async fn call(&self, op: Op<'_>) -> Result<Value, Error> {
        Ok(self.sized(op).await?.0)
    }

    /// The same, and how many bytes the whole answer had.
    pub(crate) async fn sized(&self, op: Op<'_>) -> Result<(Value, usize), Error> {
        let (method, arguments) = op.wire();
        let done = tokio::time::timeout(self.patience, self.exchange(method, arguments)).await;
        done.unwrap_or_else(|_| Err(broken(format_args!("no answer in {:?}", self.patience))))
            .map_err(|e| match e {
                Error::Broken(e) => Error::Broken(e.context(format!("mail server call {method}"))),
                Error::Refused(why) => Error::Refused(format!("{method}: {why}")),
            })
    }

    async fn exchange(&self, method: &str, arguments: Value) -> Result<(Value, usize), Error> {
        let body = json!({
            "using": [
                "urn:ietf:params:jmap:core",
                "urn:ietf:params:jmap:mail",
                "urn:stalwart:jmap",
            ],
            "methodCalls": [[method, arguments, "0"]],
        });
        let req = Request::post("/jmap/")
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .map_err(broken)?;
        let (response, _ends) = self.send(req).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(broken(format_args!("HTTP {}", status.as_u16())));
        }
        let answer = Limited::new(response.into_body(), MAX_ANSWER)
            .collect()
            .await
            .map_err(|_| broken("the answer broke off or is too large"))?
            .to_bytes();
        let size = answer.len();
        // Its own error would name what it stumbled on.
        let mut answer: Value =
            serde_json::from_slice(&answer).map_err(|_| broken("the answer is not JSON"))?;
        let mut result = taken(&mut answer, "/methodResponses/0");
        if result[0] == "error" {
            return Err(Error::Refused(refusal(&result[1])));
        }
        if result[0] != method {
            return Err(broken("not the answer to this call"));
        }
        for refused in ["notCreated", "notUpdated", "notDestroyed"] {
            let first = result[1][refused]
                .as_object()
                .and_then(|m| m.values().next());
            if let Some(why) = first {
                return Err(Error::Refused(refusal(why)));
            }
        }
        Ok((taken(&mut result, "/1"), size))
    }

    /// `req` over a connection of its own, which ends with what is returned beside the answer.
    pub(crate) async fn send(
        &self,
        mut req: Request<Full<Bytes>>,
    ) -> Result<(Response<Incoming>, Ends), Error> {
        let mut stream = self.dial.dial().await.map_err(Error::Broken)?;
        stream
            .write_all(&proxy_header(HTTP_PORT))
            .await
            .map_err(broken)?;
        let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(MAX_HEAD)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(broken)?;
        let ends = Ends(tokio::spawn(async move {
            let _ = conn.await;
        }));
        let headers = req.headers_mut();
        headers.insert(HOST, HeaderValue::from_static("localhost"));
        headers.insert(AUTHORIZATION, self.authorization.clone());
        let response = sender
            .send_request(req)
            .await
            .map_err(|_| broken("the exchange broke off"))?;
        Ok((response, ends))
    }
}

/// The part of an answer at `at`, `Null` if there is none. Indexing with `[]` to change something
/// panics where the VM left it out.
pub(crate) fn taken(answer: &mut Value, at: &str) -> Value {
    answer.pointer_mut(at).map(Value::take).unwrap_or_default()
}

/// PROXY v2: a TCP over IPv4 connection from the host itself, to `port`. The VM takes mail and
/// management from no other address, so mail is never announced as from its sender's.
pub(crate) fn proxy_header(port: u16) -> Vec<u8> {
    let mut header = b"\r\n\r\n\x00\r\nQUIT\n\x21\x11\x00\x0c".to_vec();
    header.extend(HOST_ADDRESS.octets());
    header.extend(HOST_ADDRESS.octets());
    header.extend(1u16.to_be_bytes());
    header.extend(port.to_be_bytes());
    header
}

/// A page was asked for after a letter that isn't there any more.
pub(crate) const ANCHOR_GONE: &str = "anchorNotFound";

/// What the VM says of a refusal, as far as they are words of ours.
const REASONS: &[&str] = &[
    ANCHOR_GONE,
    "accountNotFound",
    "forbidden",
    "invalidArguments",
    "invalidPatch",
    "invalidProperties",
    "limit",
    "notFound",
    "objectIsLinked",
    "overQuota",
    "primaryKeyViolation",
    "rateLimit",
    "serverFail",
    "serverUnavailable",
    "tooLarge",
    "unknownMethod",
    "validationFailed",
];
const FIELDS: &[&str] = &[
    "aliases",
    "description",
    "domainId",
    "maxDiskQuota",
    "name",
    "permissions",
    "quotas",
    "roles",
];

fn refusal(error: &Value) -> String {
    let known = |words: &[&'static str], said: &str| words.iter().find(|w| **w == said).copied();
    let kind = error["type"].as_str().and_then(|t| known(REASONS, t));
    let mut out = kind.unwrap_or("another reason").to_string();
    for key in ["properties", "validationErrors"] {
        for item in error[key].as_array().into_iter().flatten().take(8) {
            let name = item.as_str().or_else(|| item["property"].as_str());
            if let Some(field) = name.and_then(|n| known(FIELDS, n)) {
                out += " ";
                out += field;
            }
        }
    }
    out
}
