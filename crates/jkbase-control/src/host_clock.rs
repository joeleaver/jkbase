//! The host's clock for "which came first" when a guest address changes hands: when an allocation
//! took its address ([`HeldSince`]), against when a socket last heard from that address
//! (`crate::mail::peer`).
//!
//! **One clock, never stepped.** `CLOCK_MONOTONIC`: the clock TCP's own timestamps run on (the
//! kernel's jiffies advance with it, and neither counts suspend), which no NTP step, admin
//! `date -s` or edge can move relative to them. A wall clock stepped forward between an allocation
//! and an attestation would make the previous holder's data look newer than the allocation.
//!
//! **Per boot.** Monotonic time restarts at boot, so a stamp is comparable only on the host and in
//! the boot that read it: it carries both (`/proc/sys/kernel/random/boot_id`). [`holder_since`] is
//! the one rule for the others.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// When an allocation took its address, on the host clock of the host that wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldSince {
    /// The host whose clock this is: the one that wrote the row, not always the VM's (an HA
    /// reassignment is written by the leader).
    pub host_id: String,
    /// That host's boot; empty if it couldn't be read (comparable with nothing).
    pub boot_id: String,
    /// `CLOCK_MONOTONIC`, ms, in that boot.
    pub mono_ms: u64,
}

impl HeldSince {
    /// Now, on this host's clock, as the host `host_id` (the caller's own).
    pub fn now(host_id: &str) -> Self {
        HeldSince {
            host_id: host_id.to_string(),
            boot_id: boot_id().to_string(),
            mono_ms: mono_ms(),
        }
    }
}

/// `CLOCK_MONOTONIC`, ms.
pub fn mono_ms() -> u64 {
    // SAFETY: clock_gettime into a zeroed timespec; CLOCK_MONOTONIC always exists on Linux.
    let ts = unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        ts
    };
    (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
}

/// This boot's id, or `""` if the kernel won't say (then no stamp of this boot compares).
pub fn boot_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    })
}

/// Where a reader of stamps stands: its host, its boot, and when it started reading.
#[derive(Debug, Clone)]
pub struct Here {
    pub host_id: String,
    pub boot_id: String,
    /// When this reader started, `CLOCK_MONOTONIC` ms: later than any row written before this
    /// binary first ran.
    pub started_mono_ms: u64,
}

impl Here {
    /// This host now, or `None` if its boot id can't be read (nothing could be compared).
    pub fn now(host_id: &str) -> Option<Self> {
        let boot = boot_id();
        (!boot.is_empty()).then(|| Here {
            host_id: host_id.to_string(),
            boot_id: boot.to_string(),
            started_mono_ms: mono_ms(),
        })
    }
}

/// The moment, on `here`'s clock (this boot, ms), after which whatever an address says is its
/// current holder's, the allocation stamped `held`; `None` if the stamp can't be placed on it.
///
/// * **This boot** (any process: a restart keeps the clock): the stamp itself.
/// * **An earlier boot of this host:** 0. Every VM of that boot died with it, and the address
///   can't have changed hands since without the row being stamped anew, so everything this boot
///   heard from the address is the holder's.
/// * **No stamp** (a row from before stamps existed): when `here` started, which is after the row
///   was written (every row this binary writes is stamped).
/// * **Another host's clock** (an HA reassignment the leader wrote, or an unreadable boot id):
///   `None`. Its monotonic time says nothing here; the caller refuses.
pub fn holder_since(held: Option<&HeldSince>, here: &Here) -> Option<u64> {
    match held {
        None => Some(here.started_mono_ms),
        Some(h) if h.host_id != here.host_id || h.boot_id.is_empty() => None,
        Some(h) if h.boot_id == here.boot_id => Some(h.mono_ms),
        Some(_) => Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> Here {
        Here {
            host_id: "h1".into(),
            boot_id: "b2".into(),
            started_mono_ms: 500,
        }
    }

    fn stamp(host: &str, boot: &str, mono_ms: u64) -> HeldSince {
        HeldSince {
            host_id: host.into(),
            boot_id: boot.into(),
            mono_ms,
        }
    }

    #[test]
    fn a_stamp_is_placed_only_on_its_own_hosts_clock() {
        let h = here();
        assert_eq!(
            holder_since(Some(&stamp("h1", "b2", 9_000)), &h),
            Some(9_000)
        );
        assert_eq!(
            holder_since(Some(&stamp("h1", "b1", 9_000)), &h),
            Some(0),
            "earlier boot"
        );
        assert_eq!(
            holder_since(None, &h),
            Some(500),
            "unstamped: since we started"
        );
        assert_eq!(
            holder_since(Some(&stamp("h2", "b2", 1)), &h),
            None,
            "another host"
        );
        assert_eq!(
            holder_since(Some(&stamp("h1", "", 1)), &h),
            None,
            "no boot id"
        );
    }

    /// The stamp side reads `CLOCK_MONOTONIC`, which a wall-clock step doesn't move (a wall
    /// reading would be ~1.7e12 ms, far past any stamp or arrival).
    #[test]
    fn stamps_read_the_monotonic_clock() {
        let before = std::time::Instant::now();
        let a = HeldSince::now("h").mono_ms;
        std::thread::sleep(std::time::Duration::from_millis(30));
        let b = mono_ms();
        let elapsed = before.elapsed().as_millis() as u64;
        assert!(b >= a + 29 && b - a <= elapsed + 1, "{a} {b} {elapsed}");
        let wall = crate::auth::timestamp_ms();
        assert!(b < wall / 2, "monotonic, not wall: {b} vs {wall}");
        assert!(!boot_id().is_empty());
    }
}
