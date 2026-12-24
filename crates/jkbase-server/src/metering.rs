//! Host-side metering reads. All signals are measured from the host (`/proc`,
//! `/sys`, on-disk file sizes) — nothing is read from inside a (untrusted) VM.

use crate::own_db_traffic::{OwnDbBytes, OwnDbTraffic, Tap, ifindex};
use std::collections::HashMap;

/// Cumulative CPU jiffies (utime + stime) for `pid`, or `None` if unreadable.
/// Values are USER_HZ jiffies — 100/s on x86_64 Linux (the prod target); the
/// jiffies->seconds divide-by-100 is applied display-side. If the host arch ever
/// changes, switch to `libc::sysconf(_SC_CLK_TCK)`.
pub fn read_cpu_jiffies(pid: u32) -> Option<u64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The "(comm)" field can contain spaces and parens; everything after the
    // last ')' is space-separated. After it, field `state` is index 0, so
    // utime (overall field 14) is index 11 and stime (field 15) is index 12.
    let after = raw.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

/// A TAP device's counters from the host's perspective: `rx` = bytes received from the guest (its
/// egress), `tx` = bytes sent to it (its ingress).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapCounters {
    /// A device made anew under the same name has another index, and counters of its own.
    pub ifindex: u32,
    pub rx: u64,
    pub tx: u64,
    /// Packets for the guest that the device dropped: not in `tx`.
    pub tx_dropped: u64,
}

/// `None` if the device is gone, or was replaced meanwhile (skip the tick, don't reset).
pub fn read_tap(tap: &str) -> Option<TapCounters> {
    let read = |counter: &str| -> Option<u64> {
        let path = format!("/sys/class/net/{tap}/statistics/{counter}");
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    };
    let now = TapCounters {
        ifindex: ifindex(tap)?,
        rx: read("rx_bytes")?,
        tx: read("tx_bytes")?,
        tx_dropped: read("tx_dropped")?,
    };
    (self::ifindex(tap) == Some(now.ifindex)).then_some(now)
}

/// The most one dropped packet can have held (a host's segmentation offload leaves it whole).
const LARGEST_PACKET: u64 = 65536;

/// In-memory cross-tick state for delta computation. NOT persisted: the durable
/// truth is the committed `UsageBucket`; a server restart loses at most one
/// interval (the first post-restart reading re-seeds the baseline, delta=0).
#[derive(Default)]
pub struct SamplerState {
    /// project_id -> (firecracker pid, last cpu jiffies)
    pub last_cpu: HashMap<String, (u32, u64)>,
    /// project_id -> its TAP device at the last sample
    last_tap: HashMap<String, LastTap>,
    /// Own-database bytes of TAPs that could not be read since.
    own_db: HashMap<Tap, OwnDbBytes>,
}

struct LastTap {
    name: String,
    counters: TapCounters,
    /// Dropped bytes the guest may yet claim to have got, see [`SamplerState::tap_delta`].
    dropped: u64,
}

impl SamplerState {
    /// CPU jiffies consumed since the last sample. Returns 0 (and re-seeds) on
    /// first sight or a pid change (wake/redeploy/restart) so lifetime CPU is
    /// never misattributed to one interval.
    pub fn cpu_delta(&mut self, project_id: &str, pid: u32, current: u64) -> u64 {
        let delta = match self.last_cpu.get(project_id) {
            Some((last_pid, last)) if *last_pid == pid => current.saturating_sub(*last),
            _ => 0,
        };
        self.last_cpu.insert(project_id.to_string(), (pid, current));
        delta
    }

    /// The bytes to charge each VM since the last sample ([`Self::tap_delta`]). `taps`: every VM's
    /// id and TAP; `own_db`: what of their bytes is free; `read`: [`read_tap`].
    pub fn tap_deltas(
        &mut self,
        taps: &[(String, String)],
        own_db: &OwnDbTraffic,
        read: impl Fn(&str) -> Option<TapCounters>,
    ) -> HashMap<String, (u64, u64)> {
        let mut own = std::mem::take(&mut self.own_db);
        // Before any counter is read: those then hold all of these bytes.
        for (tap, moved) in own_db.take() {
            let sum = own.entry(tap).or_default();
            *sum = sum.then(moved);
        }
        let mut charged = HashMap::new();
        for (id, tap) in taps {
            let Some(now) = read(tap) else {
                // Charged with a later sample, if the device is still there then.
                self.own_db.extend(own.extract_if(|(vm, _), _| vm == id));
                continue;
            };
            let own = own.remove(&(id.clone(), now.ifindex)).unwrap_or_default();
            charged.insert(id.clone(), self.tap_delta(id, tap, now, own));
        }
        charged
    }

    /// The `(rx, tx)` bytes to charge since the last sample: what crossed the TAP, less `own_db`,
    /// what of it was between the project's app and its own database, taken from the same device
    /// (`now.ifindex`) before `now` was read.
    ///
    /// Nothing is charged on first sight (a server start) or for another TAP name; a device made
    /// anew under the name is charged from its start. `own_db` is never carried over: beyond what
    /// this interval charges it is dropped, so it can't pay for bytes that come later.
    ///
    /// A guest can acknowledge bytes the TAP dropped, which are in no counter. So as many bytes as
    /// were dropped are not credited, now or later, until nothing written before is left to
    /// acknowledge (as of the next sample: `own_db` may be older than the last drops).
    fn tap_delta(
        &mut self,
        project_id: &str,
        tap: &str,
        now: TapCounters,
        own_db: OwnDbBytes,
    ) -> (u64, u64) {
        let last = self.last_tap.get(project_id).filter(|l| l.name == tap);
        let all_dropped = now.tx_dropped.saturating_mul(LARGEST_PACKET);
        let (rx, tx, before, new) = match last {
            None => (0, 0, 0, all_dropped),
            Some(l) if l.counters.ifindex == now.ifindex => {
                let was = l.counters;
                let packets = now.tx_dropped.saturating_sub(was.tx_dropped);
                (
                    now.rx.saturating_sub(was.rx),
                    now.tx.saturating_sub(was.tx),
                    l.dropped,
                    packets.saturating_mul(LARGEST_PACKET),
                )
            }
            Some(_) => (now.rx, now.tx, 0, all_dropped),
        };
        let dropped = before.saturating_add(new);
        let dropped_left = dropped
            .saturating_sub(own_db.tx)
            .min(own_db.unacked.max(new));
        self.last_tap.insert(
            project_id.to_string(),
            LastTap {
                name: tap.to_string(),
                counters: now,
                dropped: dropped_left,
            },
        );
        (
            rx.saturating_sub(own_db.rx),
            tx.saturating_sub(own_db.tx.saturating_sub(dropped)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ifindex: u32, rx: u64, tx: u64) -> TapCounters {
        TapCounters {
            ifindex,
            rx,
            tx,
            tx_dropped: 0,
        }
    }

    fn own(rx: u64, tx: u64) -> OwnDbBytes {
        OwnDbBytes { rx, tx, unacked: 0 }
    }

    const NONE: OwnDbBytes = OwnDbBytes {
        rx: 0,
        tx: 0,
        unacked: 0,
    };

    #[test]
    fn own_database_traffic_is_taken_off_once() {
        let mut s = SamplerState::default();
        s.tap_delta("p", "tap0", at(5, 100, 100), NONE);
        let charged = s.tap_delta("p", "tap0", at(5, 1100, 2100), own(600, 1500));
        assert_eq!(charged, (400, 500));
        let charged = s.tap_delta("p", "tap0", at(5, 1200, 2200), NONE);
        assert_eq!(charged, (100, 100));
    }

    /// More credit than traffic charges nothing, in that direction alone, and is not kept for the
    /// traffic of later.
    #[test]
    fn the_rest_of_a_credit_is_dropped() {
        let mut s = SamplerState::default();
        s.tap_delta("p", "tap0", at(5, 0, 0), NONE);
        let charged = s.tap_delta("p", "tap0", at(5, 10, 50), own(1000, 0));
        assert_eq!(charged, (0, 50));
        let charged = s.tap_delta("p", "tap0", at(5, 510, 50), NONE);
        assert_eq!(charged, (500, 0));
    }

    /// A server start charges nothing of what the TAP counted before, and keeps no credit from it.
    #[test]
    fn a_first_sight_charges_and_credits_nothing() {
        let mut s = SamplerState::default();
        let charged = s.tap_delta("p", "tap0", at(5, 900, 900), own(300, 300));
        assert_eq!(charged, (0, 0));
        let charged = s.tap_delta("p", "tap0", at(5, 1000, 1000), NONE);
        assert_eq!(charged, (100, 100));
    }

    /// A new device under the old name counts from zero, even once it has passed the old one's.
    #[test]
    fn a_device_made_anew_is_charged_from_its_start() {
        let mut s = SamplerState::default();
        s.tap_delta("p", "tap0", at(5, 1000, 1000), NONE);
        let charged = s.tap_delta("p", "tap0", at(6, 1500, 200), own(1000, 50));
        assert_eq!(charged, (500, 150));
    }

    /// What the TAP dropped is no credit, however late the guest acknowledges it; once nothing
    /// waits for its acknowledgement, the drops are forgotten.
    #[test]
    fn an_acknowledged_drop_is_no_credit() {
        let drops = |tx, tx_dropped| TapCounters {
            tx_dropped,
            ..at(5, 0, tx)
        };
        let waiting = |tx, unacked| OwnDbBytes { rx: 0, tx, unacked };
        let mut s = SamplerState::default();
        s.tap_delta("p", "tap0", drops(0, 0), NONE);
        let mut charged = |now, own_db| s.tap_delta("p", "tap0", now, own_db).1;
        assert_eq!(charged(drops(9000, 1), waiting(0, 65536)), 9000);
        assert_eq!(charged(drops(18000, 1), waiting(65536, 0)), 9000);
        assert_eq!(charged(drops(27000, 1), waiting(5000, 0)), 4000);
        // Dropped and acknowledged between two samples, or dropped after `own_db` was taken.
        assert_eq!(charged(drops(36000, 2), waiting(9000, 0)), 9000);
        assert_eq!(charged(drops(45000, 2), waiting(9000, 0)), 9000);
        assert_eq!(charged(drops(54000, 2), waiting(9000, 0)), 0);
    }

    /// Each VM is credited with its own TAP's bytes. A credit waits for a device that could not be
    /// read, and goes with one that was replaced.
    #[test]
    fn each_tap_gets_its_own_credit() {
        let taps = ["p", "p.db", "q"].map(|id| (id.to_string(), format!("tap-{id}")));
        let own_db = OwnDbTraffic::default();
        let credit = |id: &str, rx, tx| own_db.moved((id.to_string(), 5), own(rx, tx));
        let mut s = SamplerState::default();
        s.tap_deltas(&taps, &own_db, |_| Some(at(5, 0, 0)));

        credit("p", 100, 900);
        credit("p.db", 900, 100);
        let readable = |tap: &str| (tap != "tap-p.db").then_some(at(5, 1000, 1000));
        let charged = s.tap_deltas(&taps, &own_db, readable);
        assert_eq!(charged.len(), 2);
        assert_eq!(charged["p"], (900, 100));
        assert_eq!(charged["q"], (1000, 1000), "another project's traffic");

        credit("p", 100, 100);
        credit("p.db", 50, 50);
        let charged = s.tap_deltas(&taps, &own_db, |tap| match tap {
            "tap-p" => Some(at(6, 2000, 2000)),
            _ => Some(at(5, 1500, 1500)),
        });
        assert_eq!(charged["p"], (2000, 2000), "another device's credit");
        assert_eq!(charged["p.db"], (550, 1350));
        assert_eq!(charged["q"], (500, 500));
        assert!(s.own_db.is_empty());
    }

    #[test]
    fn a_real_devices_counters() {
        assert_eq!(read_tap("lo").unwrap().ifindex, 1);
        assert_eq!(read_tap("jk-no-such"), None);
    }
}
