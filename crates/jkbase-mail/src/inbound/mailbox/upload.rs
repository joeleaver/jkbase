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
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::inbound::auth::{MAX_HEADER_BYTES, PREPEND_ROOM};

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
    /// To be read from where it stands.
    file: File,
    /// What there is to read of it.
    size: u64,
    /// Goes before that: another header block than the file's ([`Self::with_head`]).
    front: Vec<u8>,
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
            front: Vec::new(),
            trouble: Trouble::default(),
        })
    }

    /// The header block, without the empty line after it; `None` if it has no end where one of ours
    /// must. Then this can only go on to [`Self::with_head`].
    pub(super) async fn head(&mut self) -> io::Result<Option<Vec<u8>>> {
        let most = (MAX_HEADER_BYTES + PREPEND_ROOM) as u64;
        let mut head = Vec::new();
        (&mut self.file).take(most).read_to_end(&mut head).await?;
        Ok(crate::letter_ids::head_len(&head).map(|n| {
            head.truncate(n);
            head
        }))
    }

    /// The message with `new` in place of its first `old` bytes, and the hash of the whole. `None` if
    /// the file hasn't the bytes that `sha256` names.
    pub(super) async fn with_head(
        self,
        old: usize,
        new: Vec<u8>,
        sha256: &str,
    ) -> io::Result<Option<(Self, String)>> {
        let mut file = self.file.into_std().await;
        let read = move || {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let (mut was, mut is) = (Sha256::new(), Sha256::new());
            is.update(&new);
            file.seek(SeekFrom::Start(0))?;
            let (mut skip, mut buf) = (old, vec![0; PIECE]);
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                was.update(&buf[..n]);
                is.update(&buf[skip.min(n)..n]);
                skip -= skip.min(n);
            }
            file.seek(SeekFrom::Start(old as u64))?;
            io::Result::Ok((file, new, was, is))
        };
        let (file, front, was, is) = tokio::task::spawn_blocking(read).await??;
        if format!("{:x}", was.finalize()) != sha256 {
            return Ok(None);
        }
        let mut file = File::from_std(file);
        file.set_max_buf_size(PIECE);
        let whole = Self {
            file,
            size: self.size - old as u64,
            front,
            trouble: self.trouble,
        };
        Ok(Some((whole, format!("{:x}", is.finalize()))))
    }

    pub fn trouble(&self) -> Trouble {
        self.trouble.clone()
    }

    /// `head`, then the message.
    pub fn upload(self, mut head: Vec<u8>) -> Upload {
        head.extend_from_slice(&self.front);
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
