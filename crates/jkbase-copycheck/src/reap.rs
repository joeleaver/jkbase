//! Waiting for a child process no longer than it may take: for the guest and for its starter.

use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

/// Reap `child`, killing it if it is still there after `wait` (`None`): a process can close its
/// console and stay.
pub fn reap(child: &mut Child, wait: Duration) -> std::io::Result<Option<ExitStatus>> {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    child.wait()?;
    Ok(None)
}
