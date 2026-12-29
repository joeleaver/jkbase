//! When the keeper may try something again. By plane, not by project: a new plane of the same name
//! owes nothing for the last one. An end has a pause of its own, for memory and names wait for it.
//! Lost at a restart, which only means trying again sooner.

use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// After the first failure; twice as long after each more.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MOST: Duration = Duration::from_secs(3600);
/// After the first end without a proof; twice as long after each more. Memory and names wait for it,
/// but one that hangs may do so for days, and each try takes one of the few places for ends.
const END_AGAIN: Duration = Duration::from_secs(15);
const END_AGAIN_MOST: Duration = Duration::from_secs(240);
/// Answering for this long, after the pause the last trouble earned, makes up for it.
const STEADY: Duration = Duration::from_secs(600);
/// Health checks without an answer, in a row, that a running VM is given: about a minute and a half.
const SILENT_MOST: u32 = 12;

/// What is paced apart: a disk without room to grow must not hold up the start after a crash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Try {
    Boot,
    /// Down and up again for a larger disk.
    Grow,
    /// The same for other facts, or to find out whether they are: the end of a restore's hold must
    /// not wait for room.
    Facts,
    /// To clear the letters a restore parked.
    Parked,
}

#[derive(Default)]
pub(super) struct Pace {
    tries: HashMap<(String, Try), (u32, Instant)>,
    /// By project, as ends are: they take all its deleted planes at once.
    ends: HashMap<String, (u32, Instant)>,
    silent: HashMap<String, u32>,
}

pub(super) fn doubled(first: Duration, most: Duration, failures: u32) -> Duration {
    first
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(most)
}

fn retry_after(failures: u32) -> Duration {
    doubled(RETRY_FIRST, RETRY_MOST, failures)
}

impl Pace {
    pub(super) fn may(&self, mbx_id: &str, what: Try) -> bool {
        let tried = self.tries.get(&(mbx_id.to_string(), what));
        tried.is_none_or(|(_, until)| Instant::now() >= *until)
    }

    fn count(&mut self, mbx_id: &str, what: Try, pause: impl Fn(u32) -> Duration) {
        let now = Instant::now();
        let tried = self.tries.entry((mbx_id.into(), what)).or_insert((0, now));
        tried.0 = tried.0.saturating_add(1);
        tried.1 = now + pause(tried.0);
    }

    pub(super) fn tried(&mut self, mbx_id: &str, what: Try) {
        self.count(mbx_id, what, retry_after);
    }

    /// Its VM died. The first time it starts again at once; one that keeps dying waits longer and
    /// longer, though each start goes well.
    pub(super) fn died(&mut self, mbx_id: &str) {
        self.silent.remove(mbx_id);
        self.count(mbx_id, Try::Boot, |n| match n {
            0 | 1 => Duration::ZERO,
            n => retry_after(n - 1),
        });
    }

    pub(super) fn answered(&mut self, mbx_id: &str) {
        self.silent.remove(mbx_id);
        let now = Instant::now();
        self.tries
            .retain(|(id, _), (_, until)| id != mbx_id || now < *until + STEADY);
    }

    /// Asleep, or on its way there or back: nothing it owes an answer for.
    pub(super) fn rests(&mut self, mbx_id: &str) {
        self.silent.remove(mbx_id);
    }

    /// No answer; `true` = that was one too many.
    pub(super) fn silent(&mut self, mbx_id: &str) -> bool {
        let n = self.silent.entry(mbx_id.into()).or_default();
        *n += 1;
        *n >= SILENT_MOST
    }

    pub(super) fn may_end(&self, project: &str) -> bool {
        let until = self.ends.get(project);
        until.is_none_or(|(_, until)| Instant::now() >= *until)
    }

    pub(super) fn ended(&mut self, project: &str, well: bool) {
        if well {
            self.ends.remove(project);
            return;
        }
        let now = Instant::now();
        let ended = self.ends.entry(project.into()).or_insert((0, now));
        ended.0 = ended.0.saturating_add(1);
        ended.1 = now + doubled(END_AGAIN, END_AGAIN_MOST, ended.0);
    }

    /// The plane is gone for good.
    pub(super) fn forget(&mut self, mbx_id: &str) {
        self.tries.retain(|(id, _), _| id != mbx_id);
        self.silent.remove(mbx_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[test]
    fn retries_get_rarer_up_to_an_hour() {
        assert_eq!(retry_after(1), RETRY_FIRST);
        assert_eq!(retry_after(2), 2 * RETRY_FIRST);
        assert_eq!(retry_after(60), RETRY_MOST);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_holds_up_only_its_own_plane_and_kind() {
        let mut p = Pace::default();
        p.tried("old", Try::Grow);
        assert!(!p.may("old", Try::Grow));
        assert!(p.may("old", Try::Boot) && p.may("new", Try::Grow));
        assert!(p.may("old", Try::Facts));
        advance(RETRY_FIRST).await;
        assert!(p.may("old", Try::Grow));
    }

    /// Each start goes well, and still it can't spin.
    #[tokio::test(start_paused = true)]
    async fn one_that_keeps_dying_waits_longer_each_time() {
        let mut p = Pace::default();
        p.died("m");
        assert!(p.may("m", Try::Boot), "the first time at once");
        for pause in [RETRY_FIRST, 2 * RETRY_FIRST, 4 * RETRY_FIRST] {
            p.answered("m");
            p.died("m");
            assert!(!p.may("m", Try::Boot));
            advance(pause - Duration::from_secs(1)).await;
            assert!(!p.may("m", Try::Boot));
            advance(Duration::from_secs(1)).await;
            assert!(p.may("m", Try::Boot));
        }
        advance(STEADY).await;
        p.answered("m");
        p.died("m");
        assert!(p.may("m", Try::Boot), "it had been well for long");
    }

    #[test]
    fn only_silence_without_a_break_counts() {
        let mut p = Pace::default();
        for break_it in [Pace::answered, Pace::rests] {
            assert!((1..SILENT_MOST).all(|_| !p.silent("m")));
            break_it(&mut p, "m");
        }
        assert!((1..SILENT_MOST).all(|_| !p.silent("m")));
        assert!(!p.silent("another's"));
        assert!(p.silent("m"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_without_proof_is_tried_again_ever_later_up_to_minutes() {
        let mut p = Pace::default();
        for pause in [15, 30, 60, 120, 240, 240, 240] {
            p.ended("shop", false);
            assert!(!p.may_end("shop") && p.may_end("blog"));
            advance(Duration::from_secs(pause - 1)).await;
            assert!(!p.may_end("shop"), "{pause}");
            advance(Duration::from_secs(1)).await;
            assert!(p.may_end("shop"), "{pause}");
        }
        p.ended("shop", true);
        p.ended("shop", false);
        advance(END_AGAIN).await;
        assert!(p.may_end("shop"), "a proof makes up for it");
    }

    /// However often a boot failed or a VM died, its end is asked for at once.
    #[tokio::test(start_paused = true)]
    async fn boots_that_failed_hold_up_no_end() {
        let mut p = Pace::default();
        for _ in 0..9 {
            p.tried("shop", Try::Boot);
            p.died("shop");
        }
        assert!(!p.may("shop", Try::Boot) && p.may_end("shop"));
    }
}
