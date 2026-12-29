//! Staying out of the server's way on hard disks: one small read at a time, a rest as long as the
//! read took, a steady rate at most, a look at how busy the disks are, the hour that belongs to the
//! backup keeper, and stopping when told to.
//!
//! **How busy:** the share of the time in which a disk under the stores had a request to serve, the
//! busiest disk's ([`crate::disks`]). A hard disk serves about one at a time, so this is how much of it
//! is taken, whatever the CPUs do (`/proc/pressure/io` weighs by them) and however many writes a flush
//! queues at once. This program takes half a disk's time at most, so others may have the other half:
//! the default limit. A steady load below the limit never stops it; one above needs a higher limit,
//! which the load printed at the start is for. It is measured while this program stands still, every
//! [`Timing::work`], as its own reads count too.
//!
//! **Not in the idle I/O class,** also if started under `ionice -c3`: a page is locked while it is read
//! and a directory while it is listed, so a tenant who wants the same one would wait as long as an idle
//! request does, seconds on a busy disk. The lowest best-effort level instead, for the schedulers that
//! tell levels apart.

use crate::Stop;
use crate::disks::Busy;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 05:45 to 06:45 UTC, in seconds of the day.
const WINDOW: std::ops::Range<u64> = 20_700..24_300;

/// How long a stop may go unnoticed while waiting.
const SLICE: Duration = Duration::from_millis(100);

/// A step this slow has others in front of it: time to look at the disks again.
const SLOW: Duration = Duration::from_millis(500);

/// For the estimate: a step reads twice, a piece's inode and its first bytes, or a directory's inode
/// or place and some of its names. A hard disk takes about 10 ms for each.
const STEP_READS: Duration = Duration::from_millis(20);

/// Looks at the disks before the start.
const FIRST_LOOKS: u32 = 6;

/// What it asks of the machine, for tests to answer.
pub struct Host {
    /// [`crate::disks::busy_ms`].
    pub busy_ms: Box<dyn Fn(u64) -> Option<Busy>>,
    /// Unix time.
    pub now: Box<dyn Fn() -> u64>,
    pub stop: Box<dyn Fn() -> bool>,
    pub timing: Timing,
}

pub struct Timing {
    /// Between two looks at the disks.
    pub work: Duration,
    /// Standing still before a look, for what waited behind this program to be served.
    pub settle: Duration,
    pub look: Duration,
    /// Busy for this long without a break: stop.
    pub patience: Duration,
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// SIGHUP too: the shell it was started from may go away.
pub fn stop_on_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(signal, handler) };
    }
}

/// The lowest nice value and best-effort level, for good.
pub fn lower_priority() -> std::io::Result<()> {
    // linux/ioprio.h: class << 13 | level, of the calling thread.
    const WHO_PROCESS: libc::c_int = 1;
    const LOWEST_BEST_EFFORT: libc::c_int = 2 << 13 | 7;
    // SAFETY: plain syscalls on the calling thread (0), no pointers.
    let done = unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19) == 0
            && libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, LOWEST_BEST_EFFORT) == 0
    };
    if done {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

impl Host {
    pub fn this() -> Self {
        Self {
            busy_ms: Box::new(crate::disks::busy_ms),
            now: Box::new(|| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH);
                now.map_or(0, |d| d.as_secs())
            }),
            stop: Box::new(|| STOP.load(Ordering::Relaxed)),
            timing: Timing {
                work: Duration::from_secs(30),
                settle: Duration::from_secs(1),
                look: Duration::from_secs(5),
                patience: Duration::from_secs(600),
            },
        }
    }
}

/// What others asked of the busiest disk before the start, in percent of the time.
pub struct Load {
    pub disks: Vec<String>,
    pub lowest: u32,
    pub mean: u32,
    pub highest: u32,
}

pub struct Pace<'a> {
    host: &'a Host,
    /// The stores' file system.
    dev: u64,
    /// Between two steps.
    every: Duration,
    busy: u32,
    next: Instant,
    /// The step under way.
    began: Option<Instant>,
    next_look: Instant,
}

impl<'a> Pace<'a> {
    pub fn new(host: &'a Host, dev: u64, rate: u32, busy: u32) -> Self {
        let now = Instant::now();
        Self {
            host,
            dev,
            every: Duration::from_secs(1) / rate,
            busy,
            next: now,
            began: None,
            next_look: now,
        }
    }

    /// How long `steps` take with the disks quiet.
    pub fn estimate(&self, steps: u64) -> Duration {
        let t = &self.host.timing;
        let still = (t.settle + t.look).as_secs_f64() / t.work.as_secs_f64();
        let step = self.every.max(2 * STEP_READS).as_secs_f64();
        Duration::from_secs_f64(steps as f64 * step * (1.0 + still))
    }

    /// The load without this program, for whoever chooses the limit.
    pub fn load(&mut self) -> Result<Load, Stop> {
        self.check()?;
        let disks = self.busy_ms()?.into_keys().collect();
        let mut looks = Vec::new();
        for _ in 0..FIRST_LOOKS {
            looks.push(self.look()?);
        }
        Ok(Load {
            disks,
            lowest: looks.iter().copied().min().unwrap_or(0),
            mean: looks.iter().sum::<u32>() / FIRST_LOOKS,
            highest: looks.iter().copied().max().unwrap_or(0),
        })
    }

    /// Before each piece, and each stretch of a directory's names: wait for its turn. What was done
    /// since the last call was that step's work.
    pub fn step(&mut self) -> Result<(), Stop> {
        self.check()?;
        let now = Instant::now();
        let took = self.began.take().map_or(Duration::ZERO, |b| now - b);
        self.next = self.next.max(now + took);
        if took >= SLOW || now >= self.next_look {
            self.wait_for_quiet()?;
        }
        self.pause(self.next.saturating_duration_since(Instant::now()))?;
        // Time lost is not caught up on.
        let now = Instant::now();
        self.next = self.next.max(now) + self.every;
        self.began = Some(now);
        Ok(())
    }

    fn check(&self) -> Result<(), Stop> {
        if (self.host.stop)() {
            return Err(Stop::Signal);
        }
        if WINDOW.contains(&((self.host.now)() % 86_400)) {
            return Err(Stop::Window);
        }
        Ok(())
    }

    fn pause(&self, d: Duration) -> Result<(), Stop> {
        let until = Instant::now() + d;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(SLICE));
            self.check()?;
        }
    }

    fn busy_ms(&self) -> Result<Busy, Stop> {
        let disks = (self.host.busy_ms)(self.dev).filter(|d| !d.is_empty());
        disks.ok_or_else(|| {
            Stop::Failed("can't tell which disks the stores are on, or how busy those are".into())
        })
    }

    /// How busy the busiest disk is for [`Timing::look`], in percent.
    fn look(&self) -> Result<u32, Stop> {
        let (before, from) = (self.busy_ms()?, Instant::now());
        self.pause(self.host.timing.look)?;
        let after = self.busy_ms()?;
        let all = from.elapsed().as_secs_f64() * 1000.0;
        let busy = after.iter().filter_map(|(disk, ms)| {
            let ms = ms.saturating_sub(*before.get(disk)?);
            Some((ms as f64 * 100.0 / all).min(100.0).round() as u32)
        });
        Ok(busy.max().unwrap_or(100))
    }

    fn wait_for_quiet(&mut self) -> Result<(), Stop> {
        let t = &self.host.timing;
        let since = Instant::now();
        self.pause(t.settle)?;
        loop {
            let share = self.look()?;
            if share <= self.busy {
                self.next_look = Instant::now() + t.work;
                return Ok(());
            }
            if since.elapsed() >= t.patience {
                return Err(Stop::Busy(share));
            }
        }
    }
}
