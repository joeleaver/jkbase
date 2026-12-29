//! `jkbase-pace` — a rate limit on reading, shared by all who hold a clone of it; and the priority
//! background threads run at ([`priority`]), how they write their scratch files ([`scratch`]), and how
//! the stores wait without holding up the server ([`blocking`]).
//!
//! The off-host backup job reads whole databases, indexes and object files from the disk that
//! tenants' VMs snapshot to. The idle I/O class alone doesn't keep it out of their way: a hard
//! disk is busy with what it was already given. So the job reads no faster than a set rate, all
//! its readers together. Whoever takes no limit ([`ReadLimit::none`], the default) reads as
//! before: tenants' own requests, restores, the keeper, the slow-tier mover.
//!
//! - **First come, first served, a [`SLICE`] at a time.** Each slice books the next free time on
//!   one timeline and waits for it, so readers at the same time get equal shares, and none waits
//!   longer than one slice of each other reader: a paced upload never looks stalled.
//! - **Nothing is saved up while idle**, but for [`SLACK`], which makes up for timers that fire
//!   late.
//! - **What is counted is bytes read, not disk blocks:** a read the page cache answers counts
//!   too. The disk then does less than the rate, never more.

pub mod blocking;
pub mod priority;
pub mod scratch;

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Bytes waited for at a time.
pub const SLICE: u64 = 256 << 10;
/// How far behind the timeline may fall and still be made up for.
const SLACK: Duration = Duration::from_millis(50);
/// Longest a blocked thread sleeps before it looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(100);

struct Bucket {
    bytes_per_sec: u64,
    /// When the next slice may be read.
    next: Mutex<Instant>,
    taken: AtomicU64,
}

/// The limit, or none. Clones share it.
#[derive(Clone, Default)]
pub struct ReadLimit {
    bucket: Option<Arc<Bucket>>,
    /// Set once nobody waits for what is read ([`ReadLimit::while_wanted`]).
    unwanted: Option<Arc<AtomicBool>>,
}

/// Dropped, it ends the reads of the limit it came with ([`ReadLimit::while_wanted`]).
pub struct Wanted(Arc<AtomicBool>);

impl Drop for Wanted {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

impl ReadLimit {
    /// No limit.
    pub fn none() -> Self {
        Self::default()
    }

    /// `rate` bytes a second, at least 1.
    pub fn bytes_per_sec(rate: u64) -> Self {
        Self {
            bucket: Some(Arc::new(Bucket {
                bytes_per_sec: rate.max(1),
                next: Mutex::new(Instant::now()),
                taken: AtomicU64::new(0),
            })),
            unwanted: None,
        }
    }

    /// The rate, if there is a limit.
    pub fn rate(&self) -> Option<u64> {
        self.bucket.as_ref().map(|b| b.bytes_per_sec)
    }

    /// Bytes counted so far, by all who share the limit; 0 without one.
    pub fn taken(&self) -> u64 {
        self.bucket.as_ref().map_or(0, |b| b.taken.load(Relaxed))
    }

    /// This limit for reads on a blocking thread that end once the guard is dropped: a future's
    /// guard goes with it, so a read nobody waits for any more doesn't go on for the hour its
    /// file takes.
    pub fn while_wanted(&self) -> (Self, Wanted) {
        let flag = Arc::new(AtomicBool::new(false));
        let limit = Self {
            bucket: self.bucket.clone(),
            unwanted: Some(flag.clone()),
        };
        (limit, Wanted(flag))
    }

    /// Book `bytes`; how long until their turn.
    fn book(&self, bytes: u64) -> Duration {
        let Some(b) = &self.bucket else {
            return Duration::ZERO;
        };
        b.taken.fetch_add(bytes, Relaxed);
        // In nanoseconds, so that small reads at a high rate don't round to nothing.
        let nanos = u128::from(bytes) * 1_000_000_000 / u128::from(b.bytes_per_sec);
        let cost = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        let now = Instant::now();
        let mut next = b.next.lock().unwrap_or_else(|p| p.into_inner());
        let at = (*next).max(now.checked_sub(SLACK).unwrap_or(now));
        *next = at + cost;
        at.saturating_duration_since(now)
    }

    /// Wait until `bytes` may be read. Dropped while waiting, it has booked one slice at most.
    pub async fn take(&self, bytes: u64) {
        if self.bucket.is_none() {
            return;
        }
        let mut left = bytes;
        while left > 0 {
            let n = left.min(SLICE);
            left -= n;
            let wait = self.book(n);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    fn check_wanted(&self) -> io::Result<()> {
        match &self.unwanted {
            Some(flag) if flag.load(Relaxed) => Err(io::Error::other("nobody waits for this read")),
            _ => Ok(()),
        }
    }

    /// [`take`](Self::take) for a blocking thread. Fails, soon, once the read is not wanted.
    pub fn take_blocking(&self, bytes: u64) -> io::Result<()> {
        let mut left = bytes;
        while left > 0 {
            let n = left.min(SLICE);
            left -= n;
            self.wait_blocking(n)?;
        }
        Ok(())
    }

    /// Book `bytes`, a slice or less, and wait.
    fn wait_blocking(&self, bytes: u64) -> io::Result<()> {
        let mut wait = self.book(bytes);
        while !wait.is_zero() {
            self.check_wanted()?;
            let nap = wait.min(LOOK);
            std::thread::sleep(nap);
            wait -= nap;
        }
        Ok(())
    }

    /// `inner`, read no faster than the limit. For blocking threads only: it sleeps.
    pub fn reader<R: Read>(&self, inner: R) -> PacedReader<R> {
        PacedReader {
            inner,
            limit: self.clone(),
            owed: 0,
            begun: false,
        }
    }
}

/// [`ReadLimit::reader`]'s. Pays for a slice once it was read, so a small file costs its own bytes
/// and no more; what is owed at the end is booked, and the next reader waits for it before its
/// first byte.
pub struct PacedReader<R> {
    inner: R,
    limit: ReadLimit,
    owed: u64,
    begun: bool,
}

impl<R: Read> Read for PacedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.limit.check_wanted()?;
        if self.limit.bucket.is_none() {
            return self.inner.read(buf);
        }
        if !self.begun || self.owed >= SLICE {
            self.begun = true;
            self.limit.wait_blocking(std::mem::take(&mut self.owed))?;
        }
        let most = buf.len().min(SLICE as usize);
        let n = self.inner.read(&mut buf[..most])?;
        self.owed += n as u64;
        Ok(n)
    }
}

impl<R> Drop for PacedReader<R> {
    fn drop(&mut self) {
        self.limit.book(self.owed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    #[tokio::test(start_paused = true)]
    async fn the_rate_holds_over_a_long_read() {
        let limit = ReadLimit::bytes_per_sec(5 * MB);
        let start = Instant::now();
        limit.take(100 * MB).await;
        let took = start.elapsed().as_secs_f64();
        assert!((19.8..=20.2).contains(&took), "{took}");
        assert_eq!(limit.taken(), 100 * MB);
        // An idle hour buys no burst.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let start = Instant::now();
        limit.take(5 * MB).await;
        let took = start.elapsed().as_secs_f64();
        assert!((0.8..=1.1).contains(&took), "{took}");
    }

    /// Together they get the rate, and one that asks for little isn't kept waiting for those that
    /// ask for much.
    #[tokio::test(start_paused = true)]
    async fn readers_share_it_evenly() {
        let limit = ReadLimit::bytes_per_sec(6 * MB);
        let start = Instant::now();
        let read = async |bytes| {
            limit.clone().take(bytes).await;
            start.elapsed().as_secs_f64()
        };
        let (a, b, small) = tokio::join!(read(60 * MB), read(60 * MB), read(2 * MB));
        assert!((0.8..=1.2).contains(&small), "a third of the rate: {small}");
        for all in [a, b] {
            assert!((19.8..=20.6).contains(&all), "{all}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_limit_nothing_waits_or_counts() {
        let limit = ReadLimit::none();
        let start = Instant::now();
        limit.take(u64::MAX).await;
        assert!(start.elapsed().is_zero());
        assert_eq!((limit.taken(), limit.rate()), (0, None));
        let mut out = Vec::new();
        limit.reader(&b"abc"[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, b"abc");
    }

    #[tokio::test(start_paused = true)]
    async fn taking_nothing_costs_nothing() {
        let limit = ReadLimit::bytes_per_sec(1);
        limit.take(0).await;
        assert_eq!(limit.taken(), 0);
    }

    /// A blocking reader gets every byte, at the rate, and small files cost only their bytes.
    #[test]
    fn a_reader_is_held_to_the_rate() {
        let limit = ReadLimit::bytes_per_sec(20 * MB);
        let data: Vec<u8> = (0..4 * MB).map(|i| i as u8).collect();
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        limit.reader(&data[..]).read_to_end(&mut out).unwrap();
        assert!(out == data);
        let took = start.elapsed().as_secs_f64();
        assert!(
            took >= 0.1,
            "4 MB at 20 MB/s, less the slack and a slice: {took}"
        );
        let start = std::time::Instant::now();
        for _ in 0..100 {
            limit.reader(&data[..40_000]).read_to_end(&mut out).unwrap();
        }
        let took = start.elapsed().as_secs_f64();
        assert!(took >= 0.1, "as much again in small files: {took}");
        assert_eq!(limit.taken(), 8 * MB);
    }

    /// Whoever drops the future ends the read, also one that waits its turn.
    #[test]
    fn a_read_nobody_wants_ends_soon() {
        let limit = ReadLimit::bytes_per_sec(1);
        let (paced, wanted) = limit.while_wanted();
        let (tx, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let got = io::copy(&mut paced.reader(io::repeat(1)), &mut io::sink());
            tx.send(got).unwrap();
        });
        assert!(ended.recv_timeout(Duration::from_millis(100)).is_err());
        drop(wanted);
        let got = ended.recv_timeout(Duration::from_secs(10));
        assert!(got.expect("it ended").is_err());
    }
}
