//! Before an index copy's snapshot, the live index is read once from start to end, so that the
//! snapshot's walk in key order finds it in the page cache. On a hard disk those random reads
//! are nearly all of a copy's time. It is only a help: whatever goes wrong with it, or without
//! room for it, the snapshot is taken all the same, only slower. Not in the same turn, though, if
//! that ended first and the copy has no place to wait in ([`super::files_copy`]).
//!
//! **What it costs the others.** The read holds no lock, but it does take disk time from them. At
//! the job's idle priority ([`super::priority`]) mq-deadline lets their requests go first, for up
//! to 10 s, only among those it still has queued: not before what the disk was already given.
//! For builds that made no measurable difference (docs/build-io-priority-design.md, 3.1). What
//! it leaves in the cache is clean, so the kernel takes it back at need without writing anything;
//! but it may push out pages other tenants' machines read from this disk. So it is kept to a
//! share of the memory available ([`SHARE`]), and one copy runs at a time.

use jkbase_objectstore::ObjectStore;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

/// The index may take up to one part in this many of the memory available. The snapshot then
/// writes a copy that may be as large, also through the cache: half is left for everyone else.
const SHARE: u64 = 4;

/// Read `store`'s index into the page cache if there is room, until `deadline` at the latest or
/// until the future is dropped. Returns the bytes read if that was all of it.
pub(super) async fn warm_index(store: &ObjectStore, pid: &str, deadline: Instant) -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let Some(room) = room(&meminfo) else {
        warn!(
            "off-host index copies: can't tell how much memory is available; snapshots are slower"
        );
        return None;
    };
    // `timeout_at` alone polls the read first, however late it is.
    let read = if Instant::now() < deadline {
        timeout_at(deadline, store.warm_index(room)).await.ok()
    } else {
        None
    };
    match read {
        Some(Ok(Some(read))) => return Some(read),
        Some(Ok(None)) => info!(project = %pid, room,
            "off-host index copy: the index is too large for the memory available; its snapshot is slower"),
        Some(Err(e)) => warn!(project = %pid, error = %e,
            "off-host index copy: reading the index ahead failed; its snapshot is slower"),
        None => info!(project = %pid,
            "off-host index copy: the turn ended before the index was all read ahead"),
    }
    None
}

/// The largest index to read ahead, by `/proc/meminfo`'s `MemAvailable`: what the kernel could
/// hand out without swapping, cache it can drop included. `MemFree` would be next to nothing on
/// any server that has been up a while.
fn room(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib.saturating_mul(1024) / SHARE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_may_take_a_quarter_of_the_memory_available() {
        let text = "MemTotal:  64 kB\nMemFree:  1 kB\nMemAvailable:   40 kB\nCached: 3 kB\n";
        assert_eq!(room(text), Some(10 * 1024));
        for unknown in [
            "",
            "MemFree: 9 kB\n",
            "MemAvailable:\n",
            "MemAvailable: x kB",
        ] {
            assert_eq!(room(unknown), None, "{unknown:?}");
        }
        assert!(room(&std::fs::read_to_string("/proc/meminfo").unwrap()).is_some());
    }
}
