//! Strict line and DATA framing (P0-MAIL-4, the SMTP-smuggling rule).
//!
//! A line is bytes up to `CRLF`, at most [`MAX_LINE`] octets with the `CRLF`. A bare LF or a bare
//! CR anywhere is an error, never a line end: end of data is exactly `<CRLF>.<CRLF>`, so
//! `<LF>.<LF>`, `<CR>.<CR>`, `<LF>.<CRLF>` and `<CRLF>.<LF>` all end the session instead of a
//! message. Every framing error is fatal for the session: after one, we no longer know where the
//! client's next command starts.
//!
//! The reader buffers at most one line plus one read: it reads only when no complete line is
//! buffered, so pipelined commands wait in the client's socket, not in our memory.

use std::time::Duration;

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::Instant;

use super::MAX_LINE;

/// Bytes asked of the socket per read.
const READ_CHUNK: usize = 16 * 1024;

/// The transport: TCP, or TLS after STARTTLS.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    BareLf,
    BareCr,
    LineTooLong,
    /// The deadline passed (or the per-read timeout).
    Timeout,
    /// Stop was signalled while waiting for a command, or the drain grace ran out.
    Stopping,
    Closed,
    Io(String),
}

/// What DATA reading returns besides a message.
#[derive(Debug, PartialEq, Eq)]
pub enum DataError {
    Frame(FrameError),
    /// The message would pass the transaction's size limit.
    TooBig,
    /// The admission pool refused the bytes (this client's share, or everyone's).
    NoMemory,
}

impl From<FrameError> for DataError {
    fn from(e: FrameError) -> Self {
        DataError::Frame(e)
    }
}

/// Where a read is in the session, for the drain rule.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for a command: stop ends the wait at once.
    Command,
    /// Inside DATA: stop starts the drain grace.
    Data,
}

pub struct Reader {
    io: Box<dyn Io>,
    buf: BytesMut,
    stop: watch::Receiver<bool>,
    /// Set once stop is seen inside DATA: the latest moment DATA may still finish.
    drain_until: Option<Instant>,
    drain_grace: Duration,
}

impl Reader {
    pub fn new(io: Box<dyn Io>, stop: watch::Receiver<bool>, drain_grace: Duration) -> Reader {
        Reader {
            io,
            buf: BytesMut::with_capacity(READ_CHUNK),
            stop,
            drain_until: None,
            drain_grace,
        }
    }

    /// Bytes buffered but not consumed: after STARTTLS's `220` there must be none.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn io_mut(&mut self) -> &mut Box<dyn Io> {
        &mut self.io
    }

    /// Swap the transport (STARTTLS); the buffer must be empty.
    pub fn take_io(&mut self) -> Box<dyn Io> {
        debug_assert!(self.buf.is_empty());
        // A stand-in whose peer is gone: reads EOF, writes fail.
        std::mem::replace(&mut self.io, Box::new(tokio::io::duplex(1).0))
    }

    pub fn set_io(&mut self, io: Box<dyn Io>) {
        self.io = io;
    }

    /// Close after a final reply without destroying it. Closing a socket with unread input makes
    /// the kernel send RST, which can discard our reply before the peer reads it: a sender that
    /// sees a reset instead of `552` retries the same message for days. So send FIN, then read
    /// and discard what's still coming, briefly and boundedly.
    pub async fn linger(&mut self) {
        const MAX: usize = 1 << 20;
        const TIME: Duration = Duration::from_secs(2);
        let io = &mut self.io;
        let _ = tokio::time::timeout(TIME, async {
            let _ = io.shutdown().await;
            let mut scratch = [0u8; 8192];
            let mut seen = 0;
            while seen < MAX {
                match io.read(&mut scratch).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen += n,
                }
            }
        })
        .await;
    }

    /// Stop was signalled (whether or not a read has seen it yet).
    pub fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    /// Read one line (without its CRLF), never past `deadline`. A command line gets `idle` in
    /// all, so it can't be trickled in a byte per read; a DATA line gets `idle` per read (a
    /// long message's deadline is the DATA deadline the caller passes).
    pub async fn line(
        &mut self,
        phase: Phase,
        idle: Duration,
        deadline: Instant,
    ) -> Result<BytesMut, FrameError> {
        let deadline = match phase {
            Phase::Command => deadline.min(Instant::now() + idle),
            Phase::Data => deadline,
        };
        loop {
            if let Some(line) = take_line(&mut self.buf)? {
                return Ok(line);
            }
            self.fill(phase, idle, deadline).await?;
        }
    }

    async fn fill(
        &mut self,
        phase: Phase,
        idle: Duration,
        deadline: Instant,
    ) -> Result<(), FrameError> {
        loop {
            let stopping = *self.stop.borrow_and_update();
            if stopping {
                match phase {
                    Phase::Command => return Err(FrameError::Stopping),
                    Phase::Data => {
                        let grace = self.drain_grace;
                        self.drain_until
                            .get_or_insert_with(|| Instant::now() + grace);
                    }
                }
            }
            let mut until = deadline.min(Instant::now() + idle);
            if let Some(d) = self.drain_until {
                if Instant::now() >= d {
                    return Err(FrameError::Stopping);
                }
                until = until.min(d);
            }
            self.buf.reserve(READ_CHUNK);
            let read = tokio::time::timeout_at(until, self.io.read_buf(&mut self.buf));
            tokio::select! {
                r = read => {
                    return match r {
                        Err(_) if self.drain_until.is_some_and(|d| Instant::now() >= d) => {
                            Err(FrameError::Stopping)
                        }
                        Err(_) => Err(FrameError::Timeout),
                        Ok(Ok(0)) => Err(FrameError::Closed),
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(e)) => Err(FrameError::Io(e.to_string())),
                    };
                }
                // A stop while waiting: loop to apply it (the read is cancel-safe: bytes read
                // land in `buf` only when it completes).
                c = self.stop.changed(), if !stopping => {
                    if c.is_err() {
                        // The sender is gone: treat as stop.
                        return Err(FrameError::Stopping);
                    }
                }
            }
        }
    }

    /// Read a message after `354`: lines until `<CRLF>.<CRLF>`, dot-unstuffed (RFC 5321
    /// §4.5.2), CRLF kept. At most `max` bytes; each chunk is first charged with `reserve`.
    pub async fn data(
        &mut self,
        max: u64,
        idle: Duration,
        deadline: Instant,
        mut reserve: impl FnMut(usize) -> bool,
    ) -> Result<Vec<u8>, DataError> {
        let mut msg = Vec::new();
        let mut reserved = 0usize;
        loop {
            let line = self.line(Phase::Data, idle, deadline).await?;
            if &line[..] == b"." {
                return Ok(msg);
            }
            let body = if line.first() == Some(&b'.') {
                &line[1..]
            } else {
                &line[..]
            };
            let need = msg.len() + body.len() + 2;
            if need as u64 > max {
                return Err(DataError::TooBig);
            }
            if need > reserved {
                // Charge in steps, so the pool's lock isn't taken per line.
                let step = (need - reserved)
                    .max(64 * 1024)
                    .min(max as usize - reserved);
                if !reserve(step) {
                    return Err(DataError::NoMemory);
                }
                reserved += step;
                // Keep the allocation to what's charged (growth by doubling would overshoot it).
                msg.reserve_exact(reserved - msg.len());
            }
            msg.extend_from_slice(body);
            msg.extend_from_slice(b"\r\n");
        }
    }
}

/// Take one complete line from `buf`, if one is there. Strict: the first CR or LF must be the
/// start of a `CRLF`.
pub fn take_line(buf: &mut BytesMut) -> Result<Option<BytesMut>, FrameError> {
    match buf.iter().position(|&b| b == b'\r' || b == b'\n') {
        Some(i) => {
            if buf[i] == b'\n' {
                return Err(FrameError::BareLf);
            }
            if i + 2 > MAX_LINE {
                return Err(FrameError::LineTooLong);
            }
            match buf.get(i + 1) {
                None => Ok(None),
                Some(b'\n') => {
                    let line = buf.split_to(i);
                    buf.advance(2);
                    Ok(Some(line))
                }
                Some(_) => Err(FrameError::BareCr),
            }
        }
        None if buf.len() + 2 > MAX_LINE => Err(FrameError::LineTooLong),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn lines(input: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        let mut buf = BytesMut::from(input);
        let mut out = Vec::new();
        while let Some(l) = take_line(&mut buf)? {
            out.push(l.to_vec());
        }
        Ok(out)
    }

    #[test]
    fn crlf_only() {
        assert_eq!(
            lines(b"a\r\nb\r\n").unwrap(),
            vec![b"a".to_vec(), b"b".to_vec()]
        );
        assert_eq!(lines(b"a\nb\r\n"), Err(FrameError::BareLf));
        assert_eq!(lines(b"a\rb\r\n"), Err(FrameError::BareCr));
        assert_eq!(lines(b"a\r\r\n"), Err(FrameError::BareCr));
        assert_eq!(lines(b"\n"), Err(FrameError::BareLf));
        // A CR at the end of the buffer waits for its LF.
        assert_eq!(lines(b"a\r").unwrap(), Vec::<Vec<u8>>::new());
    }

    #[test]
    fn line_limit_counts_the_crlf() {
        let ok = [vec![b'x'; MAX_LINE - 2], b"\r\n".to_vec()].concat();
        assert_eq!(lines(&ok).unwrap().len(), 1);
        let long = [vec![b'x'; MAX_LINE - 1], b"\r\n".to_vec()].concat();
        assert_eq!(lines(&long), Err(FrameError::LineTooLong));
        // Without any line end, the limit applies to what's buffered.
        assert_eq!(lines(&vec![b'x'; MAX_LINE]), Err(FrameError::LineTooLong));
    }

    async fn read_data(input: &[u8], max: u64) -> Result<Vec<u8>, DataError> {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        client.write_all(input).await.unwrap();
        drop(client);
        let (_tx, rx) = watch::channel(false);
        let mut r = Reader::new(Box::new(server), rx, Duration::from_secs(1));
        let dl = Instant::now() + Duration::from_secs(5);
        r.data(max, Duration::from_secs(5), dl, |_| true).await
    }

    #[tokio::test]
    async fn data_ends_only_at_crlf_dot_crlf_and_unstuffs() {
        let m = read_data(b"a\r\n..b\r\n.c\r\n\r\n.\r\n", 1000)
            .await
            .unwrap();
        assert_eq!(m, b"a\r\n.b\r\nc\r\n\r\n");
        // Empty message.
        assert_eq!(read_data(b".\r\n", 1000).await.unwrap(), b"");
    }

    #[tokio::test]
    async fn smuggling_vectors_end_the_session() {
        for v in [
            &b"a\r\n\n.\n\r\nMAIL FROM:<x@y>\r\n.\r\n"[..],
            b"a\r\n.\nMAIL FROM:<x@y>\r\n.\r\n",
            b"a\n.\r\nb\r\n.\r\n",
            b"a\r.\rb\r\n.\r\n",
            b"a\r\n.\rMAIL\r\n.\r\n",
            b"a\r\n\r.\r\n.\r\n",
        ] {
            let r = read_data(v, 1000).await;
            assert!(
                matches!(
                    r,
                    Err(DataError::Frame(FrameError::BareLf | FrameError::BareCr))
                ),
                "{:?} → {r:?}",
                String::from_utf8_lossy(v)
            );
        }
    }

    #[tokio::test]
    async fn size_is_enforced_while_streaming() {
        // The cap is hit before the end marker is ever seen.
        let mut input = Vec::new();
        for _ in 0..100 {
            input.extend_from_slice(&[b'x'; 98]);
            input.extend_from_slice(b"\r\n");
        }
        assert_eq!(read_data(&input, 1000).await, Err(DataError::TooBig));
        // Exactly at the cap is fine.
        let mut ok = vec![b'x'; 998];
        ok.extend_from_slice(b"\r\n.\r\n");
        assert_eq!(read_data(&ok, 1000).await.unwrap().len(), 1000);
    }

    #[tokio::test]
    async fn eof_mid_message_is_closed() {
        assert_eq!(
            read_data(b"a\r\nb\r\n", 1000).await,
            Err(DataError::Frame(FrameError::Closed))
        );
    }
}
