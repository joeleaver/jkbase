//! A download: the pinned files of one object version, one after the other, each opened when it is
//! its turn, read under the project's limits. Before each chunk goes out, the project must still
//! exist, be within its bandwidth, and have had a file there, and called it public, within the last
//! few seconds: a deleted file ends, an overwritten one is sent to its end (but not to the CDN,
//! which would keep it: [`super::cdn`]). Anything else breaks the
//! download off: the visitor has a `Content-Length` and sees that it is short.

use super::slots::Slot;
use super::versions::Version;
use super::{Inner, MapStamp, Still, Subject};
use crate::body::ProxyBody;
use crate::edge::disk::{Charge, Disk, TenantFile};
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

/// Open one of an object's files. It must be as long as the index says: a shorter one is damaged.
pub(super) fn open_part(_: &Disk, part: Option<&(PathBuf, u64)>) -> io::Result<Arc<TenantFile>> {
    let (path, size) = part.ok_or(io::ErrorKind::UnexpectedEof)?;
    let file = File::open(path)?;
    if file.metadata()?.len() != *size {
        return Err(io::Error::other("not as long as the index says"));
    }
    // As the static edge: no readahead past what the project pays for.
    // SAFETY: plain syscall on a descriptor we own; its advice can't affect memory safety.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
    Ok(Arc::new(TenantFile::new(file)))
}

enum Step {
    Opened(Arc<TenantFile>),
    Read(Bytes),
    /// The store was asked, at this moment, and the file is there and public by this map.
    Public(Instant, MapStamp),
}

type Pending = Pin<Box<dyn Future<Output = io::Result<Step>> + Send + Sync>>;

/// `remaining` bytes of `version` from `at`.
pub(super) struct FileBody {
    files: Arc<Inner>,
    subject: Arc<Subject>,
    limits: Arc<ProjectLimits>,
    slot: Arc<Slot>,
    version: Arc<Version>,
    at: Position,
    /// The one `at` is in, once open.
    open: Option<Arc<TenantFile>>,
    remaining: u64,
    /// When the store was last asked, and the map that spoke then.
    asked: (Instant, MapStamp),
    pending: Option<Pending>,
    /// Read, and still to pass the checks.
    chunk: Option<Bytes>,
    /// The store was asked for this very chunk: it goes out however long the answer took.
    chunk_is_public: bool,
}

impl FileBody {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        files: Arc<Inner>,
        subject: Arc<Subject>,
        limits: Arc<ProjectLimits>,
        slot: Arc<Slot>,
        version: Arc<Version>,
        first: Option<Arc<TenantFile>>,
        start: u64,
        len: u64,
        asked: (Instant, MapStamp),
    ) -> Self {
        Self {
            files,
            subject,
            limits,
            slot,
            at: Position::of(&version.parts, start),
            version,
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
        if self.slot.is_lost() {
            return Some("the visitor was slow, and others were waiting");
        }
        if self.subject.lifetime.is_over() {
            return Some("the project was deleted");
        }
        self.subject.cdn.as_ref().and_then(|cdn| cdn.ended())
    }

    /// Ask whether the file is still there and public, on the threads and in the turn of the
    /// project's lookups.
    fn ask_again(&self) -> Pending {
        let (files, of) = (self.files.clone(), self.subject.clone());
        let (limits, (_, map)) = (self.limits.clone(), self.asked);
        Box::pin(async move {
            let store = files.store.clone();
            let project = of.project.clone();
            let ask = move |_: &Disk| {
                let now = Instant::now();
                match store.still_public(&of.project, &of.bucket, &of.key, map) {
                    Ok(Still::NotOpen) => None,
                    still => Some(still.map(|still| (now, still))),
                }
            };
            let asked = files.ask(&project, &limits, ask).await;
            let asked = asked.map_err(|_| io::Error::other("the store can't be asked"))?;
            match asked.map_err(io::Error::other)? {
                (now, Still::Public(map)) => Ok(Step::Public(now, map)),
                _ => Err(io::Error::other("the file is gone or no longer public")),
            }
        })
    }

    fn open_next(&self) -> Pending {
        let (files, version) = (self.files.clone(), self.version.clone());
        let (limits, part) = (self.limits.clone(), self.at.part);
        let project = self.subject.project.clone();
        Box::pin(async move {
            let slot = limits.read().await;
            let open = move |d: &Disk| open_part(d, version.parts.get(part));
            let open = files.pool.run(&project, slot, Charge::Metadata, open);
            let open = open.await.ok_or_else(|| io::Error::other("panicked"))?;
            Ok(Step::Opened(open?))
        })
    }

    /// Get the next chunk of the open file, if it is cached; else what to wait for.
    fn fill(&mut self) -> io::Result<()> {
        let Some(open) = &self.open else {
            self.pending = Some(self.open_next());
            return Ok(());
        };
        let part = self.version.parts.get(self.at.part);
        let left = part.map_or(0, |(_, size)| size - self.at.offset);
        let want = self.remaining.min(left).min(SLOW_CHUNK as u64) as usize;
        self.chunk = try_cached(&self.limits, open, self.at.offset, want)?;
        if self.chunk.is_none() {
            let read = read_in_pool(
                self.files.pool.clone(),
                self.subject.project.clone(),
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
        let size = self.version.parts.get(self.at.part).map_or(0, |p| p.1);
        if self.at.offset >= size {
            self.open = None;
            self.at.offset = 0;
            self.at.part += 1;
            // An empty one has no byte to read.
            while self
                .version
                .parts
                .get(self.at.part)
                .is_some_and(|p| p.1 == 0)
            {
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
        // Asked again, so the last chunk is out (`counted`).
        self.slot.sent();
        loop {
            if let Some(pending) = &mut self.pending {
                let step = ready!(pending.as_mut().poll(cx));
                self.pending = None;
                match step {
                    Ok(Step::Opened(file)) => self.open = Some(file),
                    Ok(Step::Read(chunk)) => self.chunk = Some(chunk),
                    Ok(Step::Public(when, map)) => {
                        self.asked = (when, map);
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
            if !self.chunk_is_public && self.asked.0.elapsed() >= self.files.cfg.recheck {
                self.chunk = Some(chunk);
                self.pending = Some(self.ask_again());
                continue;
            }
            self.chunk_is_public = false;
            self.advance(chunk.len() as u64);
            self.slot.handed(chunk.len() as u64);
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
