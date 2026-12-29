//! A download: the pinned files of one object version, one after the other, each opened when it is
//! its turn, read under the project's limits. Before each chunk goes out, the project must still
//! exist, be within its bandwidth, and have called the file public within the last few seconds.
//! Anything else breaks the download off: the visitor has a `Content-Length` and sees that it is
//! short.

use super::{Inner, PublicFile, Subject};
use crate::body::ProxyBody;
use crate::edge::disk::{Charge, TenantFile};
use crate::edge::limits::ProjectLimits;
use crate::edge::read::{SLOW_CHUNK, read_in_pool, try_cached};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use std::fs::File;
use std::future::Future;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Instant;

/// Where in an object's files a byte is.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Position {
    pub(super) part: usize,
    pub(super) offset: u64,
}

impl Position {
    pub(super) fn of(parts: &[(PathBuf, u64)], mut byte: u64) -> Self {
        for (part, (_, size)) in parts.iter().enumerate() {
            if byte < *size {
                return Self { part, offset: byte };
            }
            byte -= size;
        }
        Self {
            part: parts.len(),
            offset: 0,
        }
    }
}

/// Open one of an object's files in the project's turn, charged to it. It must be as long as the
/// index says: a shorter one is damaged.
pub(super) async fn open_part(
    files: Arc<Inner>,
    project: Arc<str>,
    limits: Arc<ProjectLimits>,
    part: Option<(PathBuf, u64)>,
) -> io::Result<Arc<TenantFile>> {
    let (path, size) = part.ok_or(io::ErrorKind::UnexpectedEof)?;
    let slot = limits.read().await;
    let open = move |_: &_| {
        let file = File::open(path)?;
        if file.metadata()?.len() != size {
            return Err(io::Error::other("not as long as the index says"));
        }
        // As the static edge: no readahead past what the project pays for.
        // SAFETY: plain syscall on a descriptor we own; its advice can't affect memory safety.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
        Ok(Arc::new(TenantFile::new(file)))
    };
    (files.pool.run(&project, slot, Charge::Metadata, open).await)
        .unwrap_or_else(|| Err(io::Error::other("open panicked")))
}

enum Step {
    Opened(Arc<TenantFile>),
    Read(Bytes),
    /// The map was asked, at this moment, and still says public.
    Public(Instant),
}

type Pending = Pin<Box<dyn Future<Output = io::Result<Step>> + Send + Sync>>;

/// `remaining` bytes of `file` from `at`.
pub(super) struct FileBody {
    files: Arc<Inner>,
    subject: Arc<Subject>,
    limits: Arc<ProjectLimits>,
    file: PublicFile,
    at: Position,
    /// The one `at` is in, once open.
    open: Option<Arc<TenantFile>>,
    remaining: u64,
    /// When the map was last asked.
    asked: Instant,
    pending: Option<Pending>,
    /// Read, and still to pass the checks.
    chunk: Option<Bytes>,
    /// The map was asked for this very chunk: it goes out however long the answer took.
    chunk_is_public: bool,
}

impl FileBody {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        files: Arc<Inner>,
        subject: Arc<Subject>,
        limits: Arc<ProjectLimits>,
        file: PublicFile,
        first: Option<Arc<TenantFile>>,
        start: u64,
        len: u64,
        asked: Instant,
    ) -> Self {
        Self {
            files,
            subject,
            limits,
            at: Position::of(&file.parts, start),
            file,
            open: first,
            remaining: len,
            asked,
            pending: None,
            chunk: None,
            chunk_is_public: false,
        }
    }

    pub(super) fn boxed_body(self) -> ProxyBody {
        self.boxed()
    }

    fn ended(&self) -> Option<&'static str> {
        if self.files.is_over_quota(&self.subject.project) {
            return Some("the project went over its bandwidth limit");
        }
        (self.subject.lifetime.is_over()).then_some("the project was deleted")
    }

    fn ask_the_map(&self) -> Pending {
        let (store, of) = (self.files.store.clone(), self.subject.clone());
        let now = Instant::now();
        let asked = tokio::spawn(async move {
            let public = store.is_public(&of.project, &of.bucket, &of.key).await;
            public.map_err(io::Error::other)
        });
        Box::pin(async move {
            match asked.await.map_err(io::Error::other)?? {
                true => Ok(Step::Public(now)),
                false => Err(io::Error::other("the file is no longer public")),
            }
        })
    }

    /// Get the next chunk of the open file, if it is cached; else what to wait for.
    fn fill(&mut self) -> io::Result<()> {
        let part = self.file.parts.get(self.at.part).cloned();
        let left = part.as_ref().map_or(0, |(_, size)| size - self.at.offset);
        let project = self.subject.project.clone();
        let Some(open) = &self.open else {
            let open = open_part(self.files.clone(), project, self.limits.clone(), part);
            self.pending = Some(Box::pin(async { Ok(Step::Opened(open.await?)) }));
            return Ok(());
        };
        let want = self.remaining.min(left).min(SLOW_CHUNK as u64) as usize;
        self.chunk = try_cached(&self.limits, open, self.at.offset, want)?;
        if self.chunk.is_none() {
            let read = read_in_pool(
                self.files.pool.clone(),
                project,
                self.limits.clone(),
                open.clone(),
                self.at.offset,
                want,
            );
            self.pending = Some(Box::pin(async { Ok(Step::Read(read.await?)) }));
        }
        Ok(())
    }

    fn advance(&mut self, by: u64) {
        self.remaining -= by;
        self.at.offset += by;
        let size = self.file.parts.get(self.at.part).map_or(0, |p| p.1);
        if self.at.offset >= size {
            self.open = None;
            self.at.offset = 0;
            self.at.part += 1;
            // An empty one has no byte to read.
            while self.file.parts.get(self.at.part).is_some_and(|p| p.1 == 0) {
                self.at.part += 1;
            }
        }
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        loop {
            if let Some(pending) = &mut self.pending {
                let step = ready!(pending.as_mut().poll(cx));
                self.pending = None;
                match step {
                    Ok(Step::Opened(file)) => self.open = Some(file),
                    Ok(Step::Read(chunk)) => self.chunk = Some(chunk),
                    Ok(Step::Public(when)) => {
                        self.asked = when;
                        self.chunk_is_public = true;
                    }
                    Err(e) => return Poll::Ready(Some(Err(e))),
                }
            }
            if self.remaining == 0 {
                return Poll::Ready(None);
            }
            // Also between a read, which may have waited long for the disk, and its chunk.
            if let Some(why) = self.ended() {
                return Poll::Ready(Some(Err(io::Error::other(why))));
            }
            let Some(chunk) = self.chunk.take() else {
                if let Err(e) = self.fill() {
                    return Poll::Ready(Some(Err(e)));
                }
                continue;
            };
            if !self.chunk_is_public && self.asked.elapsed() >= self.files.cfg.recheck {
                self.chunk = Some(chunk);
                self.pending = Some(self.ask_the_map());
                continue;
            }
            self.chunk_is_public = false;
            self.advance(chunk.len() as u64);
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let parts = [3, 0, 2].map(|n| (PathBuf::new(), n));
        for (byte, part, offset) in [(0, 0, 0), (2, 0, 2), (3, 2, 0), (4, 2, 1), (5, 3, 0)] {
            assert_eq!(Position::of(&parts, byte), Position { part, offset });
        }
    }
}
