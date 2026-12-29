//! Upload bodies: whether one is framed ([`aws_chunked`](crate::aws_chunked)), and the reader
//! that gives the engine its data either way.

use super::*;
use crate::aws_chunked::{Algorithm, ChunkedError, Decoder, Signatures};
use crate::sigv4::ChunkSigner;
use futures_util::TryStreamExt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};
use tokio_util::io::StreamReader;

const CONTENT_SHA256: &str = "x-amz-content-sha256";
const DECODED_LEN: &str = "x-amz-decoded-content-length";
const TRAILER: &str = "x-amz-trailer";

/// Whether the request says its body is framed: by `content-encoding: aws-chunked`, among others
/// or not, or by an `x-amz-content-sha256` of `STREAMING-…`. Not by
/// `x-amz-decoded-content-length`, which our own SDKs send with a plain body.
pub fn is_framed(headers: &HeaderMap) -> bool {
    names_aws_chunked(headers) || names_streaming(headers)
}

fn names_aws_chunked(headers: &HeaderMap) -> bool {
    let encodings = headers.get_all(header::CONTENT_ENCODING);
    let mut names = encodings
        .iter()
        .flat_map(|v| v.as_bytes().split(|b| *b == b','));
    names.any(|n| n.trim_ascii().eq_ignore_ascii_case(b"aws-chunked"))
}

fn names_streaming(headers: &HeaderMap) -> bool {
    const PREFIX: &[u8] = b"STREAMING-";
    let mut hashes = headers.get_all(CONTENT_SHA256).iter();
    hashes.any(|v| {
        let start = v.as_bytes().get(..PREFIX.len());
        start.is_some_and(|s| s.eq_ignore_ascii_case(PREFIX))
    })
}

/// The decoder for a framed body, `None` for a plain one. `signer` is there when whoever embeds
/// the router verified the request's signature; without it a signed body is refused.
fn decoder(
    headers: &HeaderMap,
    signer: Option<ChunkSigner>,
) -> Result<Option<Decoder>, ChunkedError> {
    if !is_framed(headers) {
        return Ok(None);
    }
    // S3 goes by x-amz-content-sha256, which is always signed. `aws-chunked` without it leaves
    // open whether there is framing: either guess could store wrong bytes.
    if !names_streaming(headers) {
        return Err(ChunkedError::Malformed(
            "content-encoding aws-chunked needs an x-amz-content-sha256 of STREAMING-...",
        ));
    }
    let hash = single(headers, CONTENT_SHA256)?.unwrap_or_default();
    let (signed, trailing) = match hash {
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER" => (false, true),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD" => (true, false),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER" => (true, true),
        other => {
            let what = format!("{CONTENT_SHA256}: {other}");
            return Err(ChunkedError::Unsupported(what));
        }
    };
    let declared = single(headers, DECODED_LEN)?
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or(ChunkedError::Malformed(
            "x-amz-decoded-content-length is required",
        ))?;
    let checksum = match (single(headers, TRAILER)?, trailing) {
        (None, false) => None,
        // Refused, not ignored: the client was promised a check nobody would make.
        (Some(name), true) => Some(
            Algorithm::from_header(name.trim())
                .ok_or_else(|| ChunkedError::Unsupported(format!("{TRAILER}: {name}")))?,
        ),
        _ => {
            return Err(ChunkedError::Malformed(
                "x-amz-trailer doesn't fit x-amz-content-sha256",
            ));
        }
    };
    let signatures = match (signed, signer) {
        (false, _) => Signatures::None,
        (true, Some(signer)) => Signatures::Verify(Box::new(signer)),
        (true, None) => {
            let what = "a body with signed chunks on a request without a signature header";
            return Err(ChunkedError::Unsupported(what.into()));
        }
    };
    Ok(Some(Decoder::new(Some(declared), checksum, signatures)))
}

/// A header that says how to read the body: sent twice, nobody could tell which one counts.
fn single<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>, ChunkedError> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().map(|v| v.to_str()).transpose();
    match (value, values.next()) {
        (Ok(value), None) => Ok(value),
        _ => Err(ChunkedError::Malformed(
            "a header that describes the body is repeated or unreadable",
        )),
    }
}

/// What the engine stores of an upload's body: its bytes, without any framing.
pub(super) fn body_reader(
    headers: &HeaderMap,
    signer: Option<ChunkSigner>,
    body: Body,
) -> Result<Box<dyn AsyncRead + Send + Unpin>, ObjectError> {
    let body = StreamReader::new(body.into_data_stream().map_err(io::Error::other));
    let Some(decoder) = decoder(headers, signer)? else {
        return Ok(Box::new(body));
    };
    Ok(Box::new(FramedReader {
        body,
        decoder,
        ended: false,
    }))
}

/// Reads the data out of a framed body. It ends only where the framing and the body both do;
/// anything else is an error, which carries its [`ObjectError`] for the engine to unwrap.
struct FramedReader<R> {
    body: R,
    decoder: Decoder,
    ended: bool,
}

impl<R: AsyncBufRead + Unpin> AsyncRead for FramedReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = out.filled().len();
        // Fills `out` as far as it can, so tiny chunks don't become as many tiny writes.
        while !this.ended && out.remaining() > 0 {
            let mut body = Pin::new(&mut this.body);
            let input = match body.as_mut().poll_fill_buf(cx) {
                Poll::Pending if out.filled().len() > before => break,
                polled => ready!(polled)?,
            };
            if input.is_empty() {
                this.decoder.finish().map_err(refused)?;
                this.ended = true;
                break;
            }
            if this.decoder.is_done() {
                let more = ChunkedError::Malformed("data after the last chunk");
                return Poll::Ready(Err(refused(more)));
            }
            let n = input.len().min(out.remaining());
            let (taken, data) = this.decoder.step(&input[..n]).map_err(refused)?;
            out.put_slice(data);
            body.consume(taken);
        }
        Poll::Ready(Ok(()))
    }
}

fn refused(e: ChunkedError) -> io::Error {
    io::Error::other(ObjectError::from(e))
}
