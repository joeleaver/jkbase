//! Memory for the chunks of files being sent. A body has at most one chunk read and not yet
//! sent ([`super::body`]), so what they take together is bounded: [`MIN_CHUNK`] for each body
//! permit, plus [`ReadLimitsConfig::chunk_memory`] that larger chunks share, of which one
//! project gets at most [`ReadLimitsConfig::chunk_memory_per_project`]. With that used up a
//! chunk is just smaller: a download slows down, and none is refused or waits.
//!
//! [`ReadLimitsConfig::chunk_memory`]: super::ReadLimitsConfig::chunk_memory
//! [`ReadLimitsConfig::chunk_memory_per_project`]: super::ReadLimitsConfig::chunk_memory_per_project

use hyper::body::Bytes;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// What every body may read at once, whatever the others hold.
pub(crate) const MIN_CHUNK: usize = 16 * 1024;
/// The semaphores count in these: a permit count is a `u32`.
const UNIT: usize = 1024;

/// A share of the memory for larger chunks.
pub(super) fn semaphore(bytes: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(bytes / UNIT))
}

/// Room for one chunk.
pub(crate) struct Room {
    size: usize,
    _more: Option<[OwnedSemaphorePermit; 2]>,
}

impl Room {
    /// Room for `want` bytes if `project` and the edge have that much, else [`MIN_CHUNK`].
    pub(super) fn new(want: usize, project: &Arc<Semaphore>, edge: &Arc<Semaphore>) -> Self {
        let Some(more) = want.checked_sub(MIN_CHUNK).filter(|m| *m > 0) else {
            return Self {
                size: want,
                _more: None,
            };
        };
        let units = more.div_ceil(UNIT) as u32;
        let take = |s: &Arc<Semaphore>| s.clone().try_acquire_many_owned(units).ok();
        let more = take(project).and_then(|p| Some([p, take(edge)?]));
        Self {
            size: if more.is_some() { want } else { MIN_CHUNK },
            _more: more,
        }
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// `chunk`, keeping its room until it is dropped.
    pub(crate) fn hold(self, chunk: Bytes) -> Bytes {
        Bytes::from_owner(Held { chunk, _room: self })
    }
}

struct Held {
    chunk: Bytes,
    _room: Room,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.chunk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_holds_its_room_until_it_is_dropped() {
        let (project, edge) = (semaphore(100 * UNIT), semaphore(150 * UNIT));
        let want = MIN_CHUNK + 100 * UNIT;
        let room = Room::new(want, &project, &edge);
        assert_eq!(room.size(), want);
        let chunk = room.hold(Bytes::from_static(b"abc"));
        assert_eq!(&chunk[..], b"abc");
        // Its project has no more, and to another project only the edge says no: neither keeps
        // what it couldn't use.
        assert_eq!(Room::new(want, &project, &edge).size(), MIN_CHUNK);
        let other = semaphore(100 * UNIT);
        assert_eq!(Room::new(want, &other, &edge).size(), MIN_CHUNK);
        assert_eq!(other.available_permits(), 100);
        // Small ones need none.
        assert_eq!(Room::new(10, &project, &edge).size(), 10);
        // A part of the chunk still holds all of it.
        let part = chunk.slice(1..2);
        drop(chunk);
        assert_eq!(project.available_permits(), 0);
        drop(part);
        assert_eq!(project.available_permits(), 100);
        assert_eq!(edge.available_permits(), 150);
    }
}
