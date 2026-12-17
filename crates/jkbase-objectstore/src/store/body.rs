use super::shared::PinGuard;
use crate::index::SegRef;
use crate::segments::{ByteStream, SegmentStore};
use futures_util::{StreamExt, TryStreamExt};
use std::sync::Arc;

/// An object's bytes as of the moment it was looked up: its segment manifest, pinned.
/// While the body is alive (until its stream is dropped) none of its segments is deleted,
/// even if the object is overwritten or deleted meanwhile, so a GET never mixes versions
/// and never loses bytes mid-stream.
pub struct ObjectBody {
    pub(super) segments: Vec<SegRef>,
    pub(super) store: Arc<dyn SegmentStore>,
    pub(super) pin: PinGuard,
}

impl ObjectBody {
    /// Stream bytes `[start, start + len)` of the object. The caller bounds the range by
    /// the object's size (it has already promised the client a Content-Length).
    pub fn stream(self, start: u64, len: u64) -> ByteStream {
        let end = start.saturating_add(len);
        let mut plan = Vec::new();
        let mut pos = 0u64;
        for s in self.segments {
            let (lo, hi) = (start.max(pos), end.min(pos + s.size));
            if lo < hi {
                plan.push((s.id, lo - pos, hi - lo));
            }
            pos += s.size;
        }
        let (store, pin) = (self.store, self.pin);
        Box::pin(
            futures_util::stream::iter(plan)
                .then(move |(id, offset, n)| {
                    // The closure owns `pin`, and the stream owns the closure: the
                    // segments stay pinned until the body is dropped.
                    let _ = &pin;
                    let store = store.clone();
                    async move { store.read(&id, offset, n).await }
                })
                .try_flatten(),
        )
    }

    /// The whole object.
    pub fn into_stream(self) -> ByteStream {
        let total = self.segments.iter().map(|s| s.size).sum();
        self.stream(0, total)
    }
}
