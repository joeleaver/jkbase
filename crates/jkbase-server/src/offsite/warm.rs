//! Before an index copy's snapshot, the live index is read once from start to end, so that the
//! snapshot's walk in key order finds it in the page cache. On a hard disk those random reads
//! are nearly all of a copy's time. It is only a help: whatever goes wrong with it, or without
//! room for it, the snapshot is taken all the same, only slower. Not in the same turn, though, if
//! that ended first and the copy has no place to wait in ([`super::files_copy`]).
//!
//! **It is also where the snapshot waits for the read limit.** The snapshot itself can't: its walk
//! holds a read transaction, and while one is open the tenant's writes grow the index by every
//! page they free. So the limit is waited for here, before the transaction, holding nothing but
//! the project's gate, which a delete cuts short. An index that isn't read ahead is waited for as
//! long, then read by the snapshot as fast as its walk goes: that burst, and the copy the
//! snapshot writes, are the job's only disk use at full speed beside the control store's snapshot
//! ([`super::control_copy`]).
//!
//! **What it costs the others.** The read holds no lock, but it does take disk time from them,
//! up to the limit, which alone keeps it out of their way. It isn't at the job's idle priority, as
//! a commit that writes a page waits for whoever reads it ([`jkbase_pace::priority`]); that would
//! let their requests go first only among those still queued, not before what the disk was already
//! given (docs/build-io-priority-design.md, 3.1). What it leaves in the cache is clean, so the kernel takes it back at need without writing anything;
//! but it may push out pages other tenants' machines read from this disk. So it is kept to a
//! share of the memory available ([`SHARE`]), and one copy runs at a time.

use jkbase_objectstore::ObjectStore;
use jkbase_pace::ReadLimit;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

/// The index may take up to one part in this many of the memory available. The snapshot then
/// writes a copy that may be as large, also through the cache: half is left for everyone else.
const SHARE: u64 = 4;

/// Read `store`'s index into the page cache if there is room, no faster than `limit`, until
/// `until` at the latest, if given, or until the future is dropped. Returns the bytes read if that
/// was all of it. If it can't be read ahead, the limit is waited for all the same (module docs).
pub(super) async fn warm_index(
    store: &ObjectStore,
    pid: &str,
    limit: &ReadLimit,
    until: Option<Instant>,
) -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let read = read_ahead(store, pid, limit, room(&meminfo));
    let Some(until) = until else {
        return read.await;
    };
    // `timeout_at` alone polls the read first, however late it is.
    if Instant::now() < until
        && let Ok(read) = timeout_at(until, read).await
    {
        return read;
    }
    info!(project = %pid, "off-host index copy: the turn ended before the index was all read ahead");
    None
}

async fn read_ahead(
    store: &ObjectStore,
    pid: &str,
    limit: &ReadLimit,
    room: Option<u64>,
) -> Option<u64> {
    match room {
        None => warn!(
            "off-host index copies: can't tell how much memory is available; snapshots are slower"
        ),
        Some(room) => match store.warm_index(room, limit).await {
            Ok(Some(read)) => return Some(read),
            Ok(None) => info!(project = %pid, room,
                "off-host index copy: the index is too large for the memory available; its snapshot is slower"),
            Err(e) => warn!(project = %pid, error = %e,
                "off-host index copy: reading the index ahead failed; its snapshot is slower"),
        },
    }
    match store.index_len().await {
        Ok(len) => limit.take(len).await,
        Err(e) => warn!(project = %pid, error = %e,
            "off-host index copy: can't tell the index's size; its snapshot isn't counted"),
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

    /// Read ahead or not, the limit is waited for by the index's size before its snapshot.
    #[tokio::test]
    async fn an_index_not_read_ahead_is_counted_all_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(dir.path()).unwrap();
        let len = s.index_len().await.unwrap();
        let limit = ReadLimit::bytes_per_sec(1 << 40);
        for (n, room) in [(1, None), (2, Some(len - 1)), (3, Some(len))] {
            let read = read_ahead(&s, "p", &limit, room).await;
            assert_eq!(read, (room == Some(len)).then_some(len));
            assert_eq!(limit.taken(), n * len, "{room:?}");
        }
        let past = Some(Instant::now());
        assert_eq!(warm_index(&s, "p", &limit, past).await, None);
        assert_eq!(limit.taken(), 3 * len, "no snapshot follows");
    }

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
