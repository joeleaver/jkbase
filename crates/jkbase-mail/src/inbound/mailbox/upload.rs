//! A mailbox's message on its way from the spool file to the server, a piece at a time: as many go at
//! once as there are mail VMs with a slot, each up to 25 MiB, which is too much to hold in memory.
//!
//! The server is promised the length the spool has on record, and gets the last piece only once the
//! file has ended there. A file that turns out shorter, longer or unreadable breaks the request off,
//! so what the server has is never a whole one.

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tokio::fs::File;
use tokio::io::{AsyncRead, ReadBuf};

/// Read at a time, and all that is held of a message besides what the connection buffers.
const PIECE: usize = 64 << 10;

/// What went wrong with the file while it was sent, if anything did: the request's own error looks
/// like the server's.
#[derive(Clone, Default)]
pub struct Trouble(Arc<OnceLock<String>>);

impl Trouble {
    pub fn get(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

/// A spooled message, open, and as long as it should be.
pub struct Spooled {
    file: File,
    size: u64,
    trouble: Trouble,
}

fn not_as_spooled(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

impl Spooled {
    pub(super) async fn open(path: &Path, size: u64) -> io::Result<Self> {
        let mut file = File::open(path).await?;
        let found = file.metadata().await?.len();
        if found != size {
            let why = format!("the file has {found} bytes, not the {size} on record");
            return Err(not_as_spooled(why));
        }
        file.set_max_buf_size(PIECE);
        Ok(Self {
            file,
            size,
            trouble: Trouble::default(),
        })
    }

    pub fn trouble(&self) -> Trouble {
        self.trouble.clone()
    }

    /// `head`, then the message.
    pub fn upload(self, head: Vec<u8>) -> Upload {
        Upload {
            head: Some(Bytes::from(head)).filter(|h| !h.is_empty()),
            file: self.file,
            unread: self.size,
            held: None,
            buf: vec![0; PIECE].into_boxed_slice(),
            ended: false,
            trouble: self.trouble,
        }
    }
}

pub struct Upload {
    head: Option<Bytes>,
    file: File,
    /// Of the promised length.
    unread: u64,
    /// The piece read last. It goes once another follows or the file has ended where it should.
    held: Option<Bytes>,
    buf: Box<[u8]>,
    ended: bool,
    trouble: Trouble,
}

impl Upload {
    /// The next piece of the file; `None` at its end, if that is where it should be.
    fn read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        let mut buf = ReadBuf::new(&mut self.buf);
        ready!(Pin::new(&mut self.file).poll_read(cx, &mut buf))?;
        let piece = buf.filled();
        let n = piece.len() as u64;
        if n == 0 && self.unread > 0 {
            return Poll::Ready(Err(not_as_spooled("the file ended early")));
        }
        if n > self.unread {
            return Poll::Ready(Err(not_as_spooled("the file goes on past its length")));
        }
        self.unread -= n;
        Poll::Ready(Ok((n > 0).then(|| Bytes::copy_from_slice(piece))))
    }
}

impl Body for Upload {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let this = &mut *self;
        if let Some(head) = this.head.take() {
            return Poll::Ready(Some(Ok(Frame::data(head))));
        }
        while !this.ended {
            match ready!(this.read(cx)) {
                Ok(Some(piece)) => {
                    if let Some(before) = this.held.replace(piece) {
                        return Poll::Ready(Some(Ok(Frame::data(before))));
                    }
                }
                Ok(None) => this.ended = true,
                Err(e) => {
                    this.ended = true;
                    this.held = None;
                    let _ = this.trouble.0.set(e.to_string());
                    return Poll::Ready(Some(Err(e)));
                }
            }
        }
        Poll::Ready(this.held.take().map(|last| Ok(Frame::data(last))))
    }

    fn size_hint(&self) -> SizeHint {
        let ready = [&self.head, &self.held];
        let ready: usize = ready.into_iter().flatten().map(Bytes::len).sum();
        SizeHint::with_exact(ready as u64 + self.unread)
    }
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;
