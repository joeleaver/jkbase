use super::shared::PinGuard;
use super::tier_types::RemoteReader;
use crate::index::SegRef;
use crate::segments::{ByteStream, READ_CHUNK, SegmentStore};
use futures_util::{StreamExt, TryStreamExt};
use std::path::PathBuf;
use std::sync::Arc;

/// An object's bytes as of the moment it was looked up: its segment manifest, pinned.
/// While the body is alive (until its stream is dropped) none of its segments is deleted,
/// even if the object is overwritten or deleted meanwhile, so a GET never mixes versions
/// and never loses bytes mid-stream.
pub struct ObjectBody {
    pub(super) segments: Vec<SegRef>,
    pub(super) store: Arc<dyn SegmentStore>,
    /// Present whenever a segment is remote ([`ObjectStore::get_object`] refuses
    /// otherwise).
    pub(super) remote: Option<Arc<dyn RemoteReader>>,
    pub(super) pin: PinGuard,
}

/// An object's bytes as local files, pinned like the [`ObjectBody`] they come from: while this
/// lives none of them is deleted, and a segment is never rewritten.
pub struct LocalObject {
    /// In order: a file, and how many bytes it holds.
    pub parts: Vec<(PathBuf, u64)>,
    _pin: PinGuard,
}

impl ObjectBody {
    /// The files the object is in, for a reader with disk limits of its own. `None` if any of it
    /// is not on this host.
    pub fn local(self) -> Option<LocalObject> {
        let parts = self.segments.iter().map(|s| match s.remote {
            Some(_) => None,
            None => Some((self.store.local_file(&s.id)?, s.size)),
        });
        Some(LocalObject {
            parts: parts.collect::<Option<_>>()?,
            _pin: self.pin,
        })
    }

    /// Stream bytes `[start, start + len)` of the object, each segment from its tier. The
    /// caller bounds the range by the object's size (it has already promised the client a
    /// Content-Length).
    pub fn stream(self, start: u64, len: u64) -> ByteStream {
        self.stream_in(start, len, READ_CHUNK)
    }

    /// [`stream`](Self::stream) with local bytes read `chunk` at a time (a remote reader has
    /// windows of its own).
    pub(super) fn stream_in(self, start: u64, len: u64, chunk: usize) -> ByteStream {
        let end = start.saturating_add(len);
        let mut plan = Vec::new();
        let mut pos = 0u64;
        for s in self.segments {
            let (lo, hi) = (start.max(pos), end.min(pos + s.size));
            if lo < hi {
                plan.push((s.clone(), lo - pos, hi - lo));
            }
            pos += s.size;
        }
        let (store, remote, pin) = (self.store, self.remote, self.pin);
        Box::pin(
            futures_util::stream::iter(plan)
                .then(move |(seg, offset, n): (SegRef, u64, u64)| {
                    // The closure owns `pin`, and the stream owns the closure: the
                    // segments stay pinned until the body is dropped.
                    let _ = &pin;
                    let (store, remote) = (store.clone(), remote.clone());
                    async move {
                        match (&seg.remote, remote) {
                            (None, _) => store.read_in(&seg.id, offset, n, chunk).await,
                            (Some(p), Some(r)) => r.read(&seg.id, p, offset, n).await,
                            (Some(_), None) => Err(std::io::Error::other(
                                "remote segment with no remote reader",
                            )),
                        }
                    }
                })
                .try_flatten(),
        )
    }

    /// [`stream`](Self::stream), with its first chunk already read: a remote copy that is
    /// missing or fails its check is an error here, before the caller sends a status line,
    /// rather than a 200 whose body stops at once. A later failure can only cut the body
    /// short of its Content-Length, which every client treats as a failed read.
    pub async fn open(self, start: u64, len: u64) -> std::io::Result<ByteStream> {
        let mut s = self.stream(start, len);
        match s.next().await {
            None => Ok(s),
            Some(Err(e)) => Err(e),
            Some(Ok(first)) => Ok(Box::pin(
                futures_util::stream::once(async { Ok(first) }).chain(s),
            )),
        }
    }

    /// The whole object.
    pub fn into_stream(self) -> ByteStream {
        let total = self.segments.iter().map(|s| s.size).sum();
        self.stream(0, total)
    }
}
