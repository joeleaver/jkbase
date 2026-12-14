//! The guest console: the byte-capped host log it drains into, and the scan for the
//! seal markers the in-guest build-runner prints ([`FETCH_COMPLETE_MARKER`],
//! [`CACHE_SYNCED_MARKER`]).

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, Notify};

/// Console marker the in-guest build-runner prints once dependency fetching is
/// done, signalling the host it may seal the network early (design §9).
pub const FETCH_COMPLETE_MARKER: &[u8] = b"[seal] FETCH-COMPLETE";

/// Console marker the in-guest build-runner prints just BEFORE
/// [`FETCH_COMPLETE_MARKER`], once it has flushed the cache drive (`syncfs`). The
/// seal-time cache capture ([`BuildVmConfig::persist_cache_from_seal`]) is only as
/// consistent as the image on disk, and the cache ext4 has NO journal: an unflushed
/// copy can be torn, or hold extracted files empty behind a committed "unpacked"
/// stamp, poisoning every later build. No marker (an old toolchain, a force-sealed
/// fetch) → no capture. A guest that lies only corrupts its own project's cache.
///
/// [`BuildVmConfig::persist_cache_from_seal`]: super::BuildVmConfig::persist_cache_from_seal
pub const CACHE_SYNCED_MARKER: &[u8] = b"[seal] CACHE-SYNCED";

/// A byte-capped writer for guest console output. Past the ceiling it discards
/// input (after a one-time marker), so a hostile guest spamming ttyS0 can
/// neither fill the host disk nor block on a full pipe.
pub(super) struct BoundedLog<W: Write> {
    inner: W,
    remaining: u64,
    truncated: bool,
}

impl<W: Write> BoundedLog<W> {
    pub(super) fn new(inner: W, max_bytes: u64) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            truncated: false,
        }
    }

    pub(super) fn write_chunk(&mut self, buf: &[u8]) -> std::io::Result<()> {
        if self.remaining == 0 {
            self.mark_truncated();
            return Ok(());
        }
        let n = self.remaining.min(buf.len() as u64) as usize;
        self.inner.write_all(&buf[..n])?;
        self.remaining -= n as u64;
        if self.remaining == 0 {
            self.mark_truncated();
        }
        Ok(())
    }

    fn mark_truncated(&mut self) {
        if !self.truncated {
            self.truncated = true;
            let _ = self
                .inner
                .write_all(b"\n[console log truncated: byte ceiling reached]\n");
        }
    }
}

/// Drain a child stdout/stderr stream into the shared, byte-capped console log,
/// and notify `seal` the first time the [`FETCH_COMPLETE_MARKER`] appears (so the
/// host can seal the network early). A [`CACHE_SYNCED_MARKER`] seen before it sets
/// `synced`. A small rolling window catches a marker even when it straddles two
/// reads.
///
/// Once the compile cache is armed (just before its attach at the seal), the same stream is
/// also scanned for its flush marker, which sets `compile_cache.synced`; output before the arm
/// never counts.
pub(super) async fn drain_into<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    log: Arc<Mutex<BoundedLog<std::fs::File>>>,
    seal: Arc<Notify>,
    synced: Arc<AtomicBool>,
    compile_cache: Arc<super::CcRun>,
) {
    let mut buf = [0u8; 8192];
    let mut scan = MarkerScan::default();
    let mut cc_scan = CompileCacheScan::default();
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                {
                    let mut guard = log.lock().await;
                    let _ = guard.write_chunk(&buf[..n]);
                }
                let (saw_synced, saw_complete) = scan.feed(&buf[..n]);
                // `synced` is stored BEFORE the seal is notified: the guest prints the
                // two markers back to back, often in one read, and the seal task reads
                // the flag as soon as it wakes.
                if saw_synced {
                    synced.store(true, Ordering::SeqCst);
                }
                if saw_complete {
                    // notify_one stores a permit if the seal task isn't yet
                    // waiting, so the wakeup is never lost.
                    seal.notify_one();
                }
                if cc_scan.feed(compile_cache.armed.load(Ordering::SeqCst), &buf[..n]) {
                    compile_cache.synced.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Rolling scan of the guest console for the seal markers. Each chunk is searched
/// together with the tail of the previous one BEFORE trimming, so a marker is found
/// whether it straddles two reads or sits anywhere inside one large read.
#[derive(Default)]
struct MarkerScan {
    tail: Vec<u8>,
    synced: bool,
    fired: bool,
}

impl MarkerScan {
    /// Feed one read; returns `(newly saw CACHE_SYNCED, newly saw FETCH_COMPLETE)`.
    /// Scanning stops after the read that carries FETCH_COMPLETE. A synced marker in
    /// that same read still counts, whatever its position: the host acts on the read
    /// only after receiving all of it, so the flush it reports has finished. One in a
    /// later read is ignored.
    fn feed(&mut self, chunk: &[u8]) -> (bool, bool) {
        if self.fired {
            return (false, false);
        }
        self.tail.extend_from_slice(chunk);
        let has = |hay: &[u8], m: &[u8]| hay.windows(m.len()).any(|w| w == m);
        let saw_synced = !self.synced && has(&self.tail, CACHE_SYNCED_MARKER);
        self.synced |= saw_synced;
        let saw_complete = has(&self.tail, FETCH_COMPLETE_MARKER);
        self.fired = saw_complete;
        let keep = FETCH_COMPLETE_MARKER.len().max(CACHE_SYNCED_MARKER.len());
        if self.tail.len() > keep {
            self.tail.drain(..self.tail.len() - keep);
        }
        (saw_synced, saw_complete)
    }
}

/// Rolling scan for the compile cache's flush marker, counting only output read while armed.
#[derive(Default)]
struct CompileCacheScan {
    tail: Vec<u8>,
}

impl CompileCacheScan {
    /// Feed one read; `true` when the marker is in it (or straddles it and an earlier armed read).
    fn feed(&mut self, armed: bool, chunk: &[u8]) -> bool {
        if !armed {
            self.tail.clear();
            return false;
        }
        let marker = super::compile_cache::COMPILE_CACHE_SYNCED_MARKER.as_bytes();
        self.tail.extend_from_slice(chunk);
        let found = self.tail.windows(marker.len()).any(|w| w == marker);
        if self.tail.len() > marker.len() {
            self.tail.drain(..self.tail.len() - marker.len());
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_cache_marker_counts_only_once_armed() {
        let mut s = CompileCacheScan::default();
        assert!(!s.feed(false, b"[ccache] SYNCED\n"), "before the attach");
        assert!(!s.feed(false, b"[ccache] SY"));
        assert!(!s.feed(true, b"NCED\n"), "half of it came before the arm");
        assert!(!s.feed(true, b"x[ccache] SY"));
        assert!(s.feed(true, b"NCED\n"), "split across two armed reads");
        let mut big = b"noise\n".repeat(2000);
        big.extend_from_slice(b"[ccache] SYNCED\n");
        big.extend(b"tail\n".repeat(2000));
        assert!(CompileCacheScan::default().feed(true, &big));
    }

    #[test]
    fn bounded_log_caps_and_marks_once() {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut bl = BoundedLog::new(&mut buf, 10);
            bl.write_chunk(b"hello").unwrap(); // 5 / 10
            bl.write_chunk(b"WORLD!!!").unwrap(); // 5 more -> hits cap + marker
            bl.write_chunk(b"discarded").unwrap(); // dropped
        }
        let s = String::from_utf8(buf).unwrap();
        assert!(s.starts_with("helloWORLD"), "got {s:?}");
        assert!(s.contains("truncated"));
        assert!(!s.contains("discarded"));
        assert_eq!(s.matches("truncated").count(), 1, "marker written once");
    }

    #[test]
    fn marker_scan_finds_markers_within_and_across_reads() {
        // Both markers in one large read, with plenty of output after them — the
        // window must not trim them away before scanning.
        let mut s = MarkerScan::default();
        let mut chunk = b"noise\n".repeat(10);
        chunk.extend_from_slice(b"[seal] CACHE-SYNCED\n[seal] FETCH-COMPLETE\n");
        chunk.extend(b"after\n".repeat(200));
        assert_eq!(s.feed(&chunk), (true, true));
        assert_eq!(
            s.feed(b"[seal] FETCH-COMPLETE"),
            (false, false),
            "fires once"
        );

        // Each marker split across two reads.
        let mut s = MarkerScan::default();
        assert_eq!(s.feed(b"xx[seal] CACHE-SY"), (false, false));
        assert_eq!(s.feed(b"NCED\n[seal] FETCH-"), (true, false));
        assert_eq!(s.feed(b"COMPLETE\n"), (false, true));

        // Old guest: fetch-complete with no synced marker.
        let mut s = MarkerScan::default();
        assert_eq!(s.feed(b"[seal] FETCH-COMPLETE\n"), (false, true));
        assert!(!s.synced);

        // Synced reported once even if repeated.
        let mut s = MarkerScan::default();
        assert_eq!(s.feed(b"[seal] CACHE-SYNCED\n"), (true, false));
        assert_eq!(s.feed(b"[seal] CACHE-SYNCED\n"), (false, false));
    }
}
