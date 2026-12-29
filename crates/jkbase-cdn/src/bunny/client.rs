//! One HTTP call to Bunny: a time limit on everything, few retries, and errors that can't carry
//! the key, a request's content or the provider's free text (which may quote either).

use super::Query;
use crate::{CdnError, Secret};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER as RETRY_AFTER_HEADER};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(5);
/// One try, body included.
const TRY: Duration = Duration::from_secs(20);
const TRIES: u32 = 3;
/// Before the second try; doubled before the third.
pub(super) const RETRY_AFTER: Duration = Duration::from_millis(500);
/// The longest a `Retry-After` is obeyed within one call. A longer one fails the call, and the
/// caller's own loop comes back.
const LONGEST_WAIT: Duration = Duration::from_secs(15);
/// A zone with every rule and hostname it may have is far below this.
const LARGEST_ANSWER: usize = 4 * 1024 * 1024;

pub(super) struct Client {
    http: reqwest::Client,
    base: String,
    pause: Duration,
}

pub(super) struct Call {
    name: &'static str,
    method: Method,
    path: String,
    query: Query,
    body: Option<Value>,
    repeatable: bool,
}

impl Call {
    pub(super) fn new(name: &'static str, method: Method, path: String) -> Self {
        Self {
            name,
            method,
            path,
            query: Vec::new(),
            body: None,
            repeatable: true,
        }
    }

    pub(super) fn body(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    pub(super) fn query(mut self, k: &'static str, v: String) -> Self {
        self.query.push((k, v));
        self
    }

    /// Doing it twice differs from doing it once: retry only what the provider surely didn't do.
    pub(super) fn once(mut self) -> Self {
        self.repeatable = false;
        self
    }
}

/// What one try came to.
enum Tried {
    Done(Vec<u8>),
    Failed(CdnError),
    /// It may work next time.
    Again {
        error: CdnError,
        /// The provider refused to look at it, so it wasn't done.
        not_done: bool,
        wait: Option<Duration>,
    },
}

impl Client {
    pub(super) fn new(base: String, key: Secret, pause: Duration) -> Result<Self, CdnError> {
        let mut key = HeaderValue::from_str(key.expose())
            .map_err(|_| CdnError::Invalid("the CDN provider key isn't one line of plain text"))?;
        key.set_sensitive(true);
        let http = reqwest::Client::builder()
            .default_headers(HeaderMap::from_iter([(
                reqwest::header::HeaderName::from_static("accesskey"),
                key,
            )]))
            .user_agent("jkbase")
            .connect_timeout(CONNECT)
            .timeout(TRY)
            // The key would go wherever a redirect says.
            .redirect(reqwest::redirect::Policy::none())
            .https_only(base.starts_with("https:"))
            .build()
            .map_err(|_| CdnError::Invalid("the HTTP client can't be built"))?;
        Ok(Self { http, base, pause })
    }

    pub(super) async fn send(&self, call: Call) -> Result<(), CdnError> {
        self.run(&call).await.map(drop)
    }

    pub(super) async fn json(&self, call: Call) -> Result<Value, CdnError> {
        serde_json::from_slice(&self.run(&call).await?).map_err(|_| CdnError::BadAnswer {
            call: call.name,
            why: "not JSON",
        })
    }

    async fn run(&self, call: &Call) -> Result<Vec<u8>, CdnError> {
        let mut tries = 1;
        loop {
            match self.attempt(call).await {
                Tried::Done(body) => return Ok(body),
                Tried::Failed(e) => return Err(e),
                Tried::Again {
                    error,
                    not_done,
                    wait,
                } => {
                    let wait = wait.unwrap_or(self.pause * (1 << (tries - 1)));
                    let may = not_done || call.repeatable;
                    if tries == TRIES || !may || wait > LONGEST_WAIT {
                        return Err(error);
                    }
                    tokio::time::sleep(wait).await;
                    tries += 1;
                }
            }
        }
    }

    async fn attempt(&self, call: &Call) -> Tried {
        let name = call.name;
        let unreachable = |e: reqwest::Error| Tried::Again {
            not_done: e.is_connect(),
            // Never the error's own text: it has the address, and with it what is purged.
            error: CdnError::Unreachable {
                call: name,
                why: if e.is_timeout() {
                    "it took too long"
                } else if e.is_connect() {
                    "no connection"
                } else {
                    "the connection broke"
                },
            },
            wait: None,
        };
        let mut req = self
            .http
            .request(call.method.clone(), format!("{}{}", self.base, call.path))
            .query(&call.query);
        if let Some(body) = &call.body {
            req = req.json(body);
        }
        let mut res = match req.send().await {
            Ok(r) => r,
            Err(e) => return unreachable(e),
        };
        let status = res.status();
        let retry_after = res
            .headers()
            .get(RETRY_AFTER_HEADER)
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        let mut body = Vec::new();
        loop {
            match res.chunk().await {
                Ok(Some(c)) if body.len() + c.len() <= LARGEST_ANSWER => body.extend_from_slice(&c),
                Ok(Some(_)) => {
                    return Tried::Failed(CdnError::BadAnswer {
                        call: name,
                        why: "too long",
                    });
                }
                Ok(None) => break,
                Err(e) => return unreachable(e),
            }
        }
        let refused = || CdnError::Refused {
            call: name,
            status: status.as_u16(),
            code: error_name(&body),
        };
        match status {
            s if s.is_success() => Tried::Done(body),
            StatusCode::TOO_MANY_REQUESTS => Tried::Again {
                error: CdnError::RateLimited { call: name },
                not_done: true,
                wait: retry_after,
            },
            StatusCode::NOT_FOUND => Tried::Failed(CdnError::NotFound { call: name }),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Tried::Failed(CdnError::Forbidden {
                    call: name,
                    status: status.as_u16(),
                })
            }
            s if s.is_server_error() => Tried::Again {
                error: refused(),
                not_done: false,
                wait: retry_after,
            },
            _ => Tried::Failed(refused()),
        }
    }
}

/// The provider's `ErrorKey`, if it looks like one. Not its message, which can quote what was sent.
fn error_name(body: &[u8]) -> String {
    let key = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| Some(v.get("ErrorKey")?.as_str()?.to_string()));
    match key {
        Some(k)
            if (1..=60).contains(&k.len())
                && k.bytes()
                    .all(|b| b.is_ascii_alphabetic() || matches!(b, b'.' | b'_')) =>
        {
            format!(" {k}")
        }
        _ => String::new(),
    }
}
