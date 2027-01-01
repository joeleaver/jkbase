//! Host-side metering reads. All signals are measured from the host (`/proc`,
//! `/sys`, on-disk file sizes) — nothing is read from inside a (untrusted) VM.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

/// USER_HZ, as `/proc` counts a process's times: 100/s on x86_64 Linux (the prod target). If the host
/// arch ever changes, switch to `libc::sysconf(_SC_CLK_TCK)`.
pub(crate) const HZ: u64 = 100;

/// Cumulative CPU jiffies (utime + stime) for `pid`, or `None` if unreadable.
/// Values are jiffies of [`HZ`]; the division to seconds is applied display-side.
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

/// `(rx_bytes, tx_bytes)` for a TAP device from the host's perspective
/// (rx = bytes received from the guest = guest egress; tx = sent to the guest =
/// guest ingress). `None` if the device is gone (skip the tick, don't reset).
pub fn read_tap_bytes(tap: &str) -> Option<(u64, u64)> {
    let base = format!("/sys/class/net/{tap}/statistics");
    let rx: u64 = std::fs::read_to_string(format!("{base}/rx_bytes"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let tx: u64 = std::fs::read_to_string(format!("{base}/tx_bytes"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some((rx, tx))
}

/// The most that one question of the host's takes off a VM's bill, each way. An honest one costs about
/// 1 KB; whoever answers with more pays for the rest.
pub const QUESTION_MOST: u64 = 8 * 1024;

/// What the host's own questions cost on each VM's TAP since the last tick, `(rx, tx)` as
/// [`read_tap_bytes`] has them. No customer pays for them.
#[derive(Clone, Default)]
pub struct OwnTraffic(Arc<Mutex<HashMap<String, (u64, u64)>>>);

impl OwnTraffic {
    /// One question to `vm_id`, once it is over.
    pub fn add(&self, vm_id: &str, (rx, tx): (u64, u64)) {
        if (rx, tx) == (0, 0) {
            return;
        }
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let own = all.entry(vm_id.to_string()).or_default();
        own.0 = own.0.saturating_add(rx.min(QUESTION_MOST));
        own.1 = own.1.saturating_add(tx.min(QUESTION_MOST));
    }

    /// To be called before the TAPs are read, so that all of it is in their counts by then.
    pub fn take(&self) -> HashMap<String, (u64, u64)> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// In-memory cross-tick state for delta computation. NOT persisted: the durable
/// truth is the committed `UsageBucket`; a server restart loses at most one
/// interval (the first post-restart reading re-seeds the baseline, delta=0).
#[derive(Default)]
pub struct SamplerState {
    /// project_id -> (firecracker pid, last cpu jiffies)
    pub last_cpu: HashMap<String, (u32, u64)>,
    /// project_id -> (tap device, last rx, last tx)
    pub last_tap: HashMap<String, (String, u64, u64)>,
    /// VM id -> what is still to come off its deltas, see [`OwnTraffic`].
    own: HashMap<String, (u64, u64)>,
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

    /// By VM id, what [`Self::tap_delta`] has for each of `allocs`, `(VM id, TAP)`, less `own`. A TAP that
    /// can't be read has none.
    pub fn tap_deltas(
        &mut self,
        own: HashMap<String, (u64, u64)>,
        allocs: &[(String, String)],
        read: impl Fn(&str) -> Option<(u64, u64)>,
    ) -> HashMap<String, (u64, u64)> {
        let allocated: HashSet<&str> = allocs.iter().map(|(id, _)| id.as_str()).collect();
        self.leave_out(own, |id| allocated.contains(id));
        let mut deltas = HashMap::new();
        for (id, tap) in allocs {
            if let Some((rx, tx)) = read(tap) {
                deltas.insert(id.clone(), self.tap_delta(id, tap, rx, tx));
            }
        }
        deltas
    }

    /// What the next [`Self::tap_delta`]s leave out. A VM without an allocation is forgotten.
    fn leave_out(&mut self, own: HashMap<String, (u64, u64)>, is_allocated: impl Fn(&str) -> bool) {
        for (id, (rx, tx)) in own {
            let o = self.own.entry(id).or_default();
            *o = (o.0.saturating_add(rx), o.1.saturating_add(tx));
        }
        self.own.retain(|id, _| is_allocated(id));
    }

    /// `(rx_delta, tx_delta)` since the last sample, without the host's own questions. Returns 0 (re-seeds) on
    /// first sight or a TAP change; treats a counter decrease (TAP recreated on
    /// wake resets to 0) as the current value being the delta.
    pub fn tap_delta(&mut self, project_id: &str, tap: &str, rx: u64, tx: u64) -> (u64, u64) {
        let (mut is_new, mut delta) = (true, (0, 0));
        if let Some((last_tap, last_rx, last_tx)) = self.last_tap.get(project_id)
            && last_tap == tap
        {
            is_new = rx < *last_rx || tx < *last_tx;
            delta = (
                if rx >= *last_rx { rx - *last_rx } else { rx },
                if tx >= *last_tx { tx - *last_tx } else { tx },
            );
        }
        self.last_tap
            .insert(project_id.to_string(), (tap.to_string(), rx, tx));
        self.without_own(project_id, delta, is_new)
    }

    /// `is_new`: the questions went over a TAP, or in a time, that nobody is billed for.
    fn without_own(&mut self, id: &str, (rx, tx): (u64, u64), is_new: bool) -> (u64, u64) {
        let Some((own_rx, own_tx)) = self.own.remove(id).filter(|_| !is_new) else {
            return (rx, tx);
        };
        // What is left over was billed at the tick before, which came in the middle of a question. No
        // more than one question's, or it would add up to traffic for free.
        let left = |own: u64, delta| own.saturating_sub(delta).min(QUESTION_MOST);
        let left = (left(own_rx, rx), left(own_tx, tx));
        if left != (0, 0) {
            self.own.insert(id.to_string(), left);
        }
        (rx.saturating_sub(own_rx), tx.saturating_sub(own_tx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: &str = "shop.db";

    /// A sampler that has seen the VM's TAP at `(1000, 1000)`.
    fn seeded() -> SamplerState {
        let mut s = SamplerState::default();
        assert_eq!(s.tap_delta(VM, "tap1", 1000, 1000), (0, 0));
        s
    }

    fn asked(s: &mut SamplerState, costs: &[(u64, u64)]) {
        let own = OwnTraffic::default();
        for c in costs {
            own.clone().add(VM, *c);
        }
        s.leave_out(own.take(), |_| true);
        assert!(own.take().is_empty(), "taken twice");
    }

    #[test]
    fn a_question_is_left_out_each_way_and_once() {
        let mut s = seeded();
        assert_eq!(s.tap_delta("shop", "tap2", 0, 0), (0, 0));
        asked(&mut s, &[(700, 500), (70, 50)]);
        assert_eq!(s.tap_delta(VM, "tap1", 6770, 1550), (5000, 0));
        // Another VM of the same project pays for all of its own.
        assert_eq!(s.tap_delta("shop", "tap2", 900, 900), (900, 900));
        assert_eq!(s.tap_delta(VM, "tap1", 6870, 1650), (100, 100));
        assert!(s.own.is_empty());
    }

    #[test]
    fn a_tick_bills_each_vm_without_its_own_questions() {
        let mut s = SamplerState::default();
        let allocs = ["shop", VM, "gone"].map(|id| (id.to_string(), format!("tap-{id}")));
        let tick = |s: &mut SamplerState, own: &OwnTraffic, bytes: u64| {
            s.tap_deltas(own.take(), &allocs, |tap| {
                (tap != "tap-gone").then_some((bytes, 2 * bytes))
            })
        };
        let own = OwnTraffic::default();
        tick(&mut s, &own, 1000);
        own.add(VM, (700, 500));
        let billed = tick(&mut s, &own, 2000);
        assert_eq!(billed.len(), 2);
        assert_eq!(billed["shop"], (1000, 2000));
        assert_eq!(billed[VM], (300, 1500));
        assert_eq!(tick(&mut s, &own, 3000)[VM], (1000, 2000));
    }

    /// A tick in the middle of a question bills its first part; the next one makes up for it.
    #[test]
    fn a_question_over_a_tick_is_made_up_for() {
        let mut s = seeded();
        assert_eq!(s.tap_delta(VM, "tap1", 1300, 1400), (300, 400));
        asked(&mut s, &[(700, 500)]);
        assert_eq!(s.tap_delta(VM, "tap1", 1700, 1500), (0, 0));
        assert_eq!(s.tap_delta(VM, "tap1", 2700, 2500), (700, 600));
        assert!(s.own.is_empty());
    }

    #[test]
    fn it_never_goes_below_zero_nor_adds_up_to_free_traffic() {
        let mut s = seeded();
        // Beyond anything that crossed the TAP, again and again.
        for _ in 0..100 {
            asked(&mut s, &[(u64::MAX, u64::MAX); 3]);
            assert_eq!(s.tap_delta(VM, "tap1", 1000, 1000), (0, 0));
        }
        let much = 1000 + 10 * QUESTION_MOST;
        let billed = 9 * QUESTION_MOST;
        assert_eq!(s.tap_delta(VM, "tap1", much, much), (billed, billed));
        assert_eq!(s.tap_delta(VM, "tap1", much + 1, much), (1, 0));
    }

    /// What was asked before the first reading, or over the TAP before this one, was never billed.
    #[test]
    fn a_new_tap_makes_up_for_nothing() {
        let mut s = SamplerState::default();
        asked(&mut s, &[(700, 500)]);
        assert_eq!(s.tap_delta(VM, "tap1", 1000, 1000), (0, 0));
        assert_eq!(s.tap_delta(VM, "tap1", 1100, 1100), (100, 100));
        // Made anew under its name, as after a sleep, then under another.
        asked(&mut s, &[(700, 500)]);
        assert_eq!(s.tap_delta(VM, "tap1", 600, 600), (600, 600));
        asked(&mut s, &[(700, 500)]);
        assert_eq!(s.tap_delta(VM, "tap3", 9000, 9000), (0, 0));
        assert_eq!(s.tap_delta(VM, "tap3", 9100, 9100), (100, 100));
        assert!(s.own.is_empty());
    }

    /// Without a TAP to read it is kept for the next tick, without an allocation it isn't.
    #[test]
    fn a_vm_that_is_gone_is_forgotten() {
        let mut s = seeded();
        asked(&mut s, &[(700, 500)]);
        s.leave_out(HashMap::new(), |id| id == VM);
        assert_eq!(s.own.len(), 1);
        s.leave_out(HashMap::from([("b".into(), (1, 1))]), |_| false);
        assert!(s.own.is_empty());
    }
}
