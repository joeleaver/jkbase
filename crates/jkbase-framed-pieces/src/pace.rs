//! Staying out of the server's way on hard disks: a steady rate, a look at how busy the disks are,
//! the hour that belongs to the backup keeper, and stopping when told to.
//!
//! How busy: `/proc/pressure/io`, the time in which some task on the host waited for a disk. It is
//! what others feel, whatever the disks are and however they are joined, where a disk's own busy time
//! says little of a queue. But it includes this program's own waiting, nearly all its time at a good
//! rate. So it is measured while this program stands still, every [`Timing::work`].

use crate::Stop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 05:45 to 06:45 UTC, in seconds of the day.
const WINDOW: std::ops::Range<u64> = 20_700..24_300;

/// How long a stop may go unnoticed while waiting.
const SLICE: Duration = Duration::from_millis(100);

/// A read this slow has others in front of it: time to look at the disks again.
const SLOW: Duration = Duration::from_millis(500);

/// What it asks of the machine, for tests to answer.
pub struct Host {
    /// Microseconds in which some task waited for a disk, since boot.
    pub waited: Box<dyn Fn() -> Option<u64>>,
    /// Unix time.
    pub now: Box<dyn Fn() -> u64>,
    pub stop: Box<dyn Fn() -> bool>,
    pub timing: Timing,
}

pub struct Timing {
    /// Between two looks at the disks.
    pub work: Duration,
    /// Standing still before a look. The kernel brings its number up to date every 2 s only.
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

impl Host {
    pub fn this() -> Self {
        Self {
            waited: Box::new(|| {
                let text = std::fs::read_to_string("/proc/pressure/io").ok()?;
                let some = text.lines().find(|l| l.starts_with("some "))?;
                some.rsplit_once("total=")?.1.trim().parse().ok()
            }),
            now: Box::new(|| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH);
                now.map_or(0, |d| d.as_secs())
            }),
            stop: Box::new(|| STOP.load(Ordering::Relaxed)),
            timing: Timing {
                work: Duration::from_secs(30),
                settle: Duration::from_millis(2500),
                look: Duration::from_secs(5),
                patience: Duration::from_secs(600),
            },
        }
    }
}

pub struct Pace<'a> {
    host: &'a Host,
    /// Between two steps.
    every: Duration,
    busy: u32,
    next: Instant,
    next_look: Instant,
}

impl<'a> Pace<'a> {
    pub fn new(host: &'a Host, rate: u32, busy: u32) -> Self {
        let now = Instant::now();
        Self {
            host,
            every: Duration::from_secs(1) / rate,
            busy,
            next: now,
            next_look: now,
        }
    }

    /// How long `steps` take with the disks quiet.
    pub fn estimate(&self, steps: u64) -> Duration {
        let t = &self.host.timing;
        let still = (t.settle + t.look).as_secs_f64() / t.work.as_secs_f64();
        Duration::from_secs_f64(steps as f64 * self.every.as_secs_f64() * (1.0 + still))
    }

    /// Before each piece, and each stretch of a directory's names: wait for its turn.
    pub fn step(&mut self) -> Result<(), Stop> {
        self.check()?;
        if Instant::now() >= self.next_look {
            self.wait_for_quiet()?;
        }
        self.pause(self.next.saturating_duration_since(Instant::now()))?;
        // Time lost is not caught up on.
        self.next = self.next.max(Instant::now()) + self.every;
        Ok(())
    }

    /// What a step's reads took.
    pub fn took(&mut self, d: Duration) {
        if d >= SLOW {
            self.next_look = Instant::now();
        }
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

    fn wait_for_quiet(&mut self) -> Result<(), Stop> {
        let t = &self.host.timing;
        let waited = || {
            (self.host.waited)().ok_or_else(|| {
                Stop::Failed("can't tell how busy the disks are: no /proc/pressure/io".into())
            })
        };
        let since = Instant::now();
        self.pause(t.settle)?;
        loop {
            let (before, from) = (waited()?, Instant::now());
            self.pause(t.look)?;
            let others = waited()?.saturating_sub(before) as f64;
            let share = others / from.elapsed().as_micros().max(1) as f64;
            if share * 100.0 <= f64::from(self.busy) {
                self.next_look = Instant::now() + t.work;
                return Ok(());
            }
            if since.elapsed() >= t.patience {
                return Err(Stop::Busy);
            }
        }
    }
}
