//! P0-CDN-10: the records are from before what the zones do. Here nothing shows it, as the mark was
//! put back with them; [`super::held`] has the rest.

use super::*;

/// As long after the copy as it takes for every DNS answer to run out.
pub(super) const LATER: u64 = NOW + 2 * DNS_WAIT_SECS;

const PHASES: [&str; 7] = [
    "free",
    "taken",
    "setting up",
    "ready",
    "serving",
    "leaving",
    "off",
];

impl World {
    /// `a` and its zone 11, brought to `phase`.
    pub(super) async fn at(phase: &str) -> Self {
        let w = World::new(1);
        w.files
            .missing
            .store(phase == "setting up", Ordering::Relaxed);
        w.files.lost.store(phase == "ready", Ordering::Relaxed);
        match phase {
            "free" => return w,
            "taken" => {
                w.store.cdn_take_zone("a", NOW).unwrap().unwrap();
                return w;
            }
            _ => w.on("a").await.unwrap(),
        }
        if matches!(phase, "leaving" | "off") {
            w.cdn.switch_off("a", NOW).await.unwrap();
        }
        if phase == "off" {
            w.cdn.pass(NOW + DNS_WAIT_SECS).await;
        }
        w.files.missing.store(false, Ordering::Relaxed);
        w.files.lost.store(false, Ordering::Relaxed);
        let now_at = format!("{:?}", w.phase("a").unwrap()).to_lowercase();
        assert!(now_at.starts_with(&phase.replace(' ', "")), "{now_at}");
        w
    }

    /// Go on to `then` with 1 TB delivered, and put the store back as it was before, and the mark.
    async fn restored(phase: &str, then: &str) -> Self {
        let mut w = Self::at(phase).await;
        let mark = w.mark();
        let old = std::fs::read(&mark).unwrap();
        let copy = w.copy();
        w.go_on_to(then).await;
        std::fs::write(&mark, old).unwrap();
        w.restore(&copy);
        assert_eq!(w.store.cdn_hold().unwrap(), CdnHold::No);
        w
    }

    pub(super) fn mark(&self) -> std::path::PathBuf {
        self._dir.path().join("mark")
    }

    pub(super) fn copy(&self) -> std::path::PathBuf {
        let copy = self._dir.path().join("copy.redb");
        let _ = std::fs::remove_file(&copy);
        self.store.snapshot_to(&copy).unwrap();
        copy
    }

    /// The server starts with the copy.
    pub(super) fn restore(&mut self, copy: &std::path::Path) {
        self.store = Store::open(copy).unwrap();
        self.store.cdn_use_mark(&self.mark(), LATER).unwrap();
        self.restart();
        self.bunny.calls();
    }

    pub(super) async fn go_on_to(&self, then: &str) {
        let w = self;
        w.on("a").await.unwrap();
        w.delivered(11, TB);
        assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
        match then {
            "off" => {
                w.cdn.switch_off("a", NOW).await.unwrap();
                w.cdn.pass(NOW + DNS_WAIT_SECS).await;
                assert_eq!(w.phase("a"), Some(CdnPhase::Off));
            }
            "deleted" => {
                w.store.tombstone_project("a").unwrap();
                let _ = w.cdn.finish_retiring("a", NOW).await;
                let done = w.cdn.finish_retiring("a", NOW + DNS_WAIT_SECS).await;
                assert_eq!(done, Ok(Retired::Done));
            }
            _ => {}
        }
    }

    fn used(&self) -> u64 {
        let s = crate::cdn::summary(&self.store, true, "a", LATER).unwrap();
        s.unwrap().this_month.used_bytes()
    }
}

/// Whatever phase the copy is from, and whatever the zone does by now: after one look it is held
/// to the budget, or was left alone and is reported; and a stop is said to be in force only if it
/// is.
#[tokio::test]
async fn every_older_record_is_held_against_the_zone() {
    for phase in PHASES {
        for then in ["serving", "off", "deleted"] {
            // With the look at the start before the emergency stop, and without.
            for look in [true, false] {
                let case = format!("{phase}, by now {then}, {look}");
                let w = World::restored(phase, then).await;
                let ours = !matches!(phase, "free" | "taken");
                if look {
                    w.cdn.pass(LATER).await;
                    let z = w.zone(11);
                    let serves = matches!(
                        w.phase("a"),
                        Some(CdnPhase::Ready | CdnPhase::Serving | CdnPhase::Leaving { .. })
                    );
                    match ours {
                        true => {
                            assert!(z.blocked || (serves && z.cap == 2 * TB), "{case}");
                            assert_eq!(w.used(), TB, "{case}");
                        }
                        false => assert!(w.parked(11), "{case}"),
                    }
                }
                let set = w.cdn.set_budget("a", 0, LATER).await.unwrap().unwrap();
                assert_eq!(set.in_force, w.zone(11).blocked, "{case}: {set:?}");
                assert_eq!(set.in_force, ours || then != "serving", "{case}: {set:?}");
                if !ours {
                    let calls = w.bunny.calls();
                    assert!(calls.iter().all(|c| c == "read 11"), "{case}: {calls:?}");
                }
            }
        }
    }
}

/// The copy says `Off`, and the zone has been switched on since: it is stopped, and taken out of
/// service in the safe order. If it hasn't our key any more, it isn't touched.
#[tokio::test]
async fn a_zone_that_serves_though_switched_off_is_stopped() {
    let w = World::restored("off", "serving").await;
    w.cdn.pass(LATER).await;
    let z = w.zone(11);
    assert!(z.blocked && z.hostnames.len() == 1);
    assert_eq!(w.files.led("a.files.test"), None);
    w.cdn.pass(LATER + DNS_WAIT_SECS).await;
    assert_eq!(w.phase("a"), Some(CdnPhase::Off));
    assert!(w.zone(11).hostnames.is_empty() && w.zone(11).cap == 1);
    w.check();

    let w = World::restored("off", "serving").await;
    w.change(11, |z| {
        let key = TokenKey::new(&"0".repeat(32)).unwrap();
        z.wanted.as_mut().unwrap().token_key = key;
    });
    w.cdn.pass(LATER).await;
    let calls = w.bunny.calls();
    assert!(calls.iter().all(|c| c == "read 11"), "{calls:?}");
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    assert!(a.failing.unwrap().contains("left alone"));
    let set = w.cdn.set_budget("a", 0, LATER).await.unwrap().unwrap();
    assert!(!set.in_force, "{set:?}");
}
