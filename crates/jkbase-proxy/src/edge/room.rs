//! Memory for the chunks of files being sent. A body has at most one chunk read and not yet
//! sent ([`super::body`]), so what they take together is bounded: [`MIN_CHUNK`] for each body
//! permit, plus [`ReadLimitsConfig::chunk_memory`] that larger chunks share. One project may
//! hold at most [`ReadLimitsConfig::chunk_memory_per_project`] of that, and less as it fills:
//! the same part of what is free. So projects whose visitors sit on their chunks can't use it
//! up between them, and the next project still gets large ones. (One that held more before
//! others came shrinks as its chunks are sent.) Without room a chunk is just
//! smaller: a download slows down, and none is refused or waits.
//!
//! [`ReadLimitsConfig::chunk_memory`]: super::ReadLimitsConfig::chunk_memory
//! [`ReadLimitsConfig::chunk_memory_per_project`]: super::ReadLimitsConfig::chunk_memory_per_project

use hyper::body::Bytes;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// What every body may read at once, whatever the others hold.
pub(crate) const MIN_CHUNK: usize = 16 * 1024;
/// What the memory is counted in: a page, so that chunks stay whole pages.
const UNIT: usize = 4096;

/// Memory for larger chunks.
pub(super) struct Memory {
    free: Arc<Semaphore>,
    total: usize,
}

impl Memory {
    pub(super) fn new(bytes: usize) -> Self {
        let total = bytes / UNIT;
        Self {
            free: Arc::new(Semaphore::new(total)),
            total,
        }
    }

    fn free(&self) -> usize {
        self.free.available_permits()
    }

    /// Up to `want` units of `self`, a project's part of `edge`.
    fn take(&self, want: usize, edge: &Self) -> Option<(usize, [OwnedSemaphorePermit; 2])> {
        let share = self.total * edge.free() / edge.total.max(1);
        let units = want.min(share.saturating_sub(self.total - self.free()));
        let take = |m: &Self| m.free.clone().try_acquire_many_owned(units as u32).ok();
        (units > 0).then_some(())?;
        // `None` too if another chunk took it just now.
        Some((units, [take(self)?, take(edge)?]))
    }
}

/// Room for one chunk.
pub(crate) struct Room {
    size: usize,
    _more: Option<[OwnedSemaphorePermit; 2]>,
}

impl Room {
    /// Room for `want` bytes, or for what `project` may have now, but [`MIN_CHUNK`] at least.
    pub(super) fn new(want: usize, project: &Memory, edge: &Memory) -> Self {
        let more = want.saturating_sub(MIN_CHUNK).div_ceil(UNIT);
        let (units, more) = project.take(more, edge).unzip();
        Self {
            size: want.min(MIN_CHUNK + units.unwrap_or(0) * UNIT),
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
        let (project, edge) = (Memory::new(100 * UNIT), Memory::new(150 * UNIT));
        let want = MIN_CHUNK + 100 * UNIT;
        let room = Room::new(want, &project, &edge);
        assert_eq!(room.size(), want);
        let chunk = room.hold(Bytes::from_static(b"abc"));
        assert_eq!(&chunk[..], b"abc");
        // Its project has no more; another gets as large a part of what is left.
        assert_eq!(Room::new(want, &project, &edge).size(), MIN_CHUNK);
        let other = Memory::new(100 * UNIT);
        assert_eq!(Room::new(want, &other, &edge).size(), MIN_CHUNK + 33 * UNIT);
        assert_eq!((other.free(), edge.free()), (100, 50));
        // Small ones need none.
        assert_eq!(Room::new(10, &project, &edge).size(), 10);
        // A part of the chunk still holds all of it.
        let part = chunk.slice(1..2);
        drop(chunk);
        assert_eq!(project.free(), 0);
        drop(part);
        assert_eq!(project.free(), 100);
        assert_eq!(edge.free(), 150);
    }

    #[test]
    fn projects_that_hold_all_they_get_leave_some_for_the_next() {
        let edge = Memory::new(128 * 1024 * 1024);
        let projects: Vec<_> = (0..21).map(|_| Memory::new(16 * 1024 * 1024)).collect();
        let want = 256 * 1024;
        let mut held = Vec::new();
        for project in &projects[..20] {
            held.extend((0..512).map(|_| Room::new(want, project, &edge)));
        }
        assert_eq!(Room::new(want, &projects[20], &edge).size(), want);
    }
}
