//! `aws-chunked`, the framing AWS SDKs put around an upload's data so that a checksum or
//! signatures can travel with it:
//!
//! ```text
//! <hex size>[;chunk-signature=<64 hex>]\r\n<data>\r\n        any number of times
//! 0[;chunk-signature=<64 hex>]\r\n
//! [x-amz-checksum-<algorithm>:<base64>\r\n]                   minio-go: `\n\r\n`
//! [x-amz-trailer-signature:<64 hex>\r\n]                      signed, with a checksum
//! \r\n
//! ```
//!
//! [`Decoder`] takes it apart and does no I/O. Tenants write these bytes: every line is bounded,
//! and anything that isn't exactly the above is refused. [`opening`] and [`closing`] recognise
//! framing from a file's first and last bytes alone.

mod checksum;
#[cfg(test)]
pub(crate) mod recorded;
#[cfg(test)]
mod tests;

pub use checksum::Algorithm;

use crate::sigv4::ChunkSigner;
use checksum::Checksum;
use sha2::{Digest, Sha256};

/// The longest line, without its line end. The longest valid one has 97 bytes, or a few
/// more where a trailer has spaces around its value.
const MAX_LINE: usize = 128;

/// Framing allowed on top of one byte for each byte of data. Not S3's minimum of 8 KiB a chunk:
/// the JavaScript SDK sends one chunk for each piece its stream yields, however small.
const FRAMING_SLACK: u64 = 64 * 1024;

const TRAILER_SIGNATURE: &str = "x-amz-trailer-signature";

/// The most bytes `decoded_len` bytes may take framed.
pub fn max_framed_len(decoded_len: u64) -> u64 {
    decoded_len.saturating_mul(2).saturating_add(FRAMING_SLACK)
}

/// Why a framed body is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChunkedError {
    #[error("malformed aws-chunked upload: {0}")]
    Malformed(&'static str),
    #[error("the aws-chunked body ended before its last chunk was complete")]
    Truncated,
    #[error("the body holds {actual} bytes; x-amz-decoded-content-length declared {declared}")]
    WrongLength { declared: u64, actual: u64 },
    #[error("the {0} sent with the body does not match its content")]
    ChecksumMismatch(&'static str),
    #[error("the signature of a chunk or of the trailer does not match")]
    SignatureMismatch,
    #[error("{0} is not supported")]
    Unsupported(String),
}

type Result<T> = std::result::Result<T, ChunkedError>;

/// What a stream's chunk signatures are checked against.
pub enum Signatures {
    /// The unsigned form: a signature is refused.
    None,
    Verify(Box<ChunkSigner>),
    /// The signed form, signatures read past. Only for bytes already stored, whose request is
    /// gone; never for an upload.
    Unchecked,
}

enum State {
    /// In a chunk's size line.
    Size,
    /// In a chunk's data, `left` (never 0) bytes before its end.
    Data {
        left: u64,
    },
    /// In the line end after a chunk's data.
    DataEnd,
    Checksum,
    TrailerSignature,
    /// In the empty line that closes the stream.
    Close,
    Done,
}

/// Decodes one framed stream, given to it in pieces of any size.
pub struct Decoder {
    state: State,
    line: Vec<u8>,
    declared: Option<u64>,
    /// Data bytes announced by the size lines so far.
    decoded: u64,
    /// Bytes so far that aren't data.
    framing: u64,
    checksum: Option<(Algorithm, Checksum)>,
    /// The checksum's trailer as it is signed.
    trailer: String,
    signatures: Signatures,
    chunk_sha256: Sha256,
    chunk_signature: String,
}

impl Decoder {
    /// `declared`: how many data bytes there must be, which also bounds the framing; `None` only
    /// for a stream whose own length is bounded. `checksum`: the trailer that must follow the
    /// data; `None` allows none.
    pub fn new(declared: Option<u64>, checksum: Option<Algorithm>, signatures: Signatures) -> Self {
        Self {
            state: State::Size,
            line: Vec::new(),
            declared,
            decoded: 0,
            framing: 0,
            checksum: checksum.map(|a| (a, Checksum::new(a))),
            trailer: String::new(),
            signatures,
            chunk_sha256: Sha256::new(),
            chunk_signature: String::new(),
        }
    }

    /// Take the start of `input`: how many bytes were taken, and the data they ended with (often
    /// none). Call again with the rest. Less than all of `input` is taken only after data or at
    /// the stream's end ([`is_done`](Self::is_done)), past which nothing is.
    ///
    /// Data is handed out before its chunk's signature and the checksum are known to be right:
    /// it counts only once [`finish`](Self::finish) succeeds. After an error, stop.
    pub fn step<'a>(&mut self, input: &'a [u8]) -> Result<(usize, &'a [u8])> {
        let mut at = 0;
        while at < input.len() {
            match self.state {
                State::Done => break,
                State::Data { left } => {
                    let rest = &input[at..];
                    let n = usize::try_from(left).map_or(rest.len(), |l| l.min(rest.len()));
                    self.take_data(&rest[..n], left - n as u64)?;
                    return Ok((at + n, &rest[..n]));
                }
                _ => {
                    self.take_line_byte(input[at])?;
                    at += 1;
                }
            }
        }
        Ok((at, &[]))
    }

    /// Whether the stream has ended, complete and with everything in it right.
    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// To be called at the end of the input.
    pub fn finish(&self) -> Result<()> {
        if self.is_done() {
            Ok(())
        } else {
            Err(ChunkedError::Truncated)
        }
    }

    fn take_data(&mut self, data: &[u8], left: u64) -> Result<()> {
        if let Some((_, checksum)) = &mut self.checksum {
            checksum.update(data);
        }
        if matches!(self.signatures, Signatures::Verify(_)) {
            self.chunk_sha256.update(data);
        }
        self.state = State::Data { left };
        if left == 0 {
            self.check_chunk_signature()?;
            self.state = State::DataEnd;
        }
        Ok(())
    }

    fn take_line_byte(&mut self, byte: u8) -> Result<()> {
        self.framing += 1;
        if let Some(declared) = self.declared
            && self.framing > declared.saturating_add(FRAMING_SLACK)
        {
            return Err(ChunkedError::Malformed("too many small chunks"));
        }
        if byte != b'\n' {
            // One more than the limit, for the line end's `\r`.
            if self.line.len() > MAX_LINE {
                return Err(ChunkedError::Malformed("line too long"));
            }
            self.line.push(byte);
            return Ok(());
        }
        // minio-go sends the checksum's line as it signs it, its `\n` included, before the line end.
        if matches!(self.state, State::Checksum) && is_checksum_unended(&self.line) {
            self.line.push(byte);
            return Ok(());
        }
        let mut line = std::mem::take(&mut self.line);
        if line.pop() != Some(b'\r') {
            return Err(ChunkedError::Malformed("line not ended by CRLF"));
        }
        self.state = self.take_line(&line)?;
        line.clear();
        self.line = line;
        Ok(())
    }

    /// Act on a whole line; the state after it.
    fn take_line(&mut self, line: &[u8]) -> Result<State> {
        let signed = !matches!(self.signatures, Signatures::None);
        match self.state {
            State::Size => self.take_size(line, signed),
            State::DataEnd if line.is_empty() => Ok(State::Size),
            State::DataEnd => Err(ChunkedError::Malformed("chunk longer than its size")),
            State::Checksum => {
                self.take_checksum(line)?;
                Ok(if signed {
                    State::TrailerSignature
                } else {
                    State::Close
                })
            }
            State::TrailerSignature => {
                let signature =
                    trailer_signature(line).ok_or(ChunkedError::Malformed("trailer signature"))?;
                if let Signatures::Verify(signer) = &mut self.signatures
                    && !signer.verify_trailer(&self.trailer, signature)
                {
                    return Err(ChunkedError::SignatureMismatch);
                }
                Ok(State::Close)
            }
            State::Close if line.is_empty() => Ok(State::Done),
            State::Close => Err(ChunkedError::Malformed("unexpected trailer")),
            State::Data { .. } | State::Done => unreachable!("not in a line"),
        }
    }

    fn take_size(&mut self, line: &[u8], signed: bool) -> Result<State> {
        let (size, signature) = size_line(line).ok_or(ChunkedError::Malformed("chunk size"))?;
        if signature.is_some() != signed {
            return Err(ChunkedError::Malformed(
                "chunk signatures don't fit x-amz-content-sha256",
            ));
        }
        self.chunk_signature = signature.unwrap_or_default().to_string();
        if size > 0 {
            let decoded = self.decoded.checked_add(size);
            self.decoded = decoded
                .filter(|&d| self.declared.is_none_or(|declared| d <= declared))
                .ok_or(ChunkedError::Malformed(
                    "more data than x-amz-decoded-content-length",
                ))?;
            return Ok(State::Data { left: size });
        }
        if let Some(declared) = self.declared
            && declared != self.decoded
        {
            return Err(ChunkedError::WrongLength {
                declared,
                actual: self.decoded,
            });
        }
        self.check_chunk_signature()?;
        Ok(match self.checksum {
            Some(_) => State::Checksum,
            None => State::Close,
        })
    }

    fn take_checksum(&mut self, line: &[u8]) -> Result<()> {
        let (algorithm, value) =
            checksum_line(line).ok_or(ChunkedError::Malformed("checksum trailer"))?;
        let Some((_, checksum)) = self.checksum.take().filter(|(a, _)| *a == algorithm) else {
            return Err(ChunkedError::Malformed(
                "the trailer is not the one x-amz-trailer names",
            ));
        };
        if checksum.finish() != value {
            return Err(ChunkedError::ChecksumMismatch(algorithm.header()));
        }
        self.trailer = format!("{}:{value}\n", algorithm.header());
        Ok(())
    }

    fn check_chunk_signature(&mut self) -> Result<()> {
        if let Signatures::Verify(signer) = &mut self.signatures {
            let sha256 = format!("{:x}", self.chunk_sha256.finalize_reset());
            if !signer.verify_chunk(&sha256, &self.chunk_signature) {
                return Err(ChunkedError::SignatureMismatch);
            }
        }
        Ok(())
    }
}

/// How a file that looks framed begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opening {
    /// The first chunk's size.
    pub size: u64,
    pub signed: bool,
}

/// Read `head`, a file's first bytes (128 are enough), as the first chunk's size line. `None` if
/// it isn't one. A short unsigned line is weak evidence alone: a text file can start `64\r\n`.
pub fn opening(head: &[u8]) -> Option<Opening> {
    let end = head.windows(2).position(|w| w == b"\r\n")?;
    let (size, signature) = size_line(&head[..end])?;
    Some(Opening {
        size,
        signed: signature.is_some(),
    })
}

/// How a file that looks framed ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closing {
    /// Where in the given bytes the last chunk's size line starts.
    pub at: usize,
    pub signed: bool,
    pub checksum: Option<Algorithm>,
}

/// Read the end of `tail`, a file's last bytes (512 are enough; all of a shorter file), as a
/// zero-size chunk, its trailers and nothing after them. `None` if it isn't that. The values are
/// checked for form only: whether they are right takes a [`Decoder`] over the whole file.
pub fn closing(tail: &[u8]) -> Option<Closing> {
    // The closing chunk follows a line end, or is the whole file (an empty upload).
    let after_line_end = tail.windows(2).enumerate().filter(|(_, w)| *w == b"\r\n");
    let mut starts = std::iter::once(0).chain(after_line_end.map(|(i, _)| i + 2));
    starts.find_map(|at| closing_at(tail, at))
}

fn closing_at(tail: &[u8], at: usize) -> Option<Closing> {
    let mut rest = &tail[at..];
    let mut line = || {
        let end = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = &rest[..end];
        rest = &rest[end + 2..];
        Some(line)
    };
    let (0, signature) = size_line(line()?)? else {
        return None;
    };
    let signed = signature.is_some();
    let mut next = line()?;
    let mut checksum = None;
    if !next.is_empty() {
        checksum = Some(checksum_line(next)?.0);
        next = line()?;
        if signed {
            trailer_signature(next)?;
            next = line()?;
        }
    }
    (next.is_empty() && rest.is_empty()).then_some(Closing {
        at,
        signed,
        checksum,
    })
}

/// `<hex size>[;chunk-signature=<64 hex>]`, without its line end.
fn size_line(line: &[u8]) -> Option<(u64, Option<&str>)> {
    let line = std::str::from_utf8(line).ok()?;
    let (size, signature) = match line.split_once(';') {
        Some((size, ext)) => (size, Some(ext.strip_prefix("chunk-signature=")?)),
        None => (line, None),
    };
    // `from_str_radix` alone would take a sign.
    if !(1..=16).contains(&size.len()) || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if signature.is_some_and(|s| !is_signature(s)) {
        return None;
    }
    Some((u64::from_str_radix(size, 16).ok()?, signature))
}

fn checksum_line(line: &[u8]) -> Option<(Algorithm, &str)> {
    let (name, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
    let (algorithm, value) = (Algorithm::from_header(name)?, value.trim());
    algorithm.is_value(value).then_some((algorithm, value))
}

/// A whole checksum line so far without any line end.
fn is_checksum_unended(line: &[u8]) -> bool {
    !line.ends_with(b"\r") && !line.ends_with(b"\n") && checksum_line(line).is_some()
}

fn trailer_signature(line: &[u8]) -> Option<&str> {
    let (name, value) = std::str::from_utf8(line).ok()?.split_once(':')?;
    let value = value.trim();
    (name.eq_ignore_ascii_case(TRAILER_SIGNATURE) && is_signature(value)).then_some(value)
}

fn is_signature(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
