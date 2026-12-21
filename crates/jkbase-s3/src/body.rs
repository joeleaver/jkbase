//! Reading response bodies with a ceiling. The provider is not trusted to send what it should:
//! every body read here is bounded before it is buffered, so a hostile or broken endpoint
//! can't run the server (one process for every tenant) out of memory.

use crate::{Error, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Error bodies: enough for `<Code>` and a readable `<Message>`; the rest is dropped.
pub(crate) const ERROR_MAX: u64 = 8 << 10;
/// Small XML answers (retention, multipart create/complete).
pub(crate) const XML_MAX: u64 = 1 << 20;
/// One listing page: 1,000 entries whose keys may be up to 1 KiB, entity-escaped.
pub(crate) const LIST_PAGE_MAX: u64 = 16 << 20;

/// The whole body, refusing (without reading further) anything over `max` bytes.
pub(crate) async fn capped(resp: reqwest::Response, max: u64, what: &str) -> Result<Bytes> {
    capped_counted(resp, max, what, &AtomicU64::new(0)).await
}

/// [`capped`], adding each chunk's length to `received` as it arrives (refused ones too: they
/// were sent).
pub(crate) async fn capped_counted(
    resp: reqwest::Response,
    max: u64,
    what: &str,
    received: &AtomicU64,
) -> Result<Bytes> {
    let too_big = || Error::Protocol(format!("{what}: response larger than {max} bytes"));
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(too_big());
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(Error::Http)?;
        received.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        if (out.len() + chunk.len()) as u64 > max {
            return Err(too_big());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.into())
}

/// [`capped`], as UTF-8 text (XML).
pub(crate) async fn capped_text(resp: reqwest::Response, max: u64, what: &str) -> Result<String> {
    let b = capped(resp, max, what).await?;
    String::from_utf8(b.into()).map_err(|_| Error::Protocol(format!("{what}: not UTF-8")))
}

/// At most the first `max` bytes of an error body, lossily decoded; never fails (an
/// unreadable error body is reported as an empty one).
pub(crate) async fn prefix(resp: reqwest::Response, max: u64) -> String {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        let room = max as usize - out.len();
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if out.len() as u64 >= max {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
