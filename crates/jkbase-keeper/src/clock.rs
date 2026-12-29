//! The time, during a run that may take hours. What is due is worked out from one moment, the
//! run's start, so that every step agrees; whether something is *from the future* can only be
//! asked of the time it is now, or whatever arrives during a long run would seem to be.

use std::time::Instant;

pub struct Clock {
    start: u64,
    began: Instant,
}

impl Clock {
    /// A clock that says `start` now, and goes on by the machine's monotonic one: setting the
    /// machine's time during a run changes nothing.
    pub fn from(start: u64) -> Self {
        let began = Instant::now();
        Self { start, began }
    }

    /// When the run started.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// The time now, never before the start.
    pub fn now(&self) -> u64 {
        self.start + self.began.elapsed().as_secs()
    }
}
