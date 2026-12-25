//! Who is asked first, and how many at once.

use super::*;
use crate::mail_vm::reconcile::Reconciler;
use crate::platform::PlatformState;
use jkbase_control::store::{Silent, Store};
use jkbase_proxy::mail_ports::sessions::MailSessions;

struct Line {
    _dir: tempfile::TempDir,
    p: Arc<Prober>,
    plane: MailboxPlane,
}

fn line() -> Line {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    let platform = PlatformState::for_test(dir.path(), store.clone());
    let platform = Arc::new(tokio::sync::Mutex::new(platform));
    let domain = "shop.example";
    jkbase_control::store::test_support::mail_sender(&store, "shop", "t1", domain, false, 1);
    store.enable_mailboxes("shop", "t1", 1 << 20, 1).unwrap();
    let plane = store.mailbox_plane("shop").unwrap().unwrap();
    let wake: jkbase_proxy::WakeCallback = Arc::new(|_| Box::pin(std::future::pending()));
    let reconciler = Reconciler::with_clock(platform, store, MailSessions::new(), wake, || 1);
    Line {
        _dir: dir,
        p: Prober::new(Deliverer::new(reconciler, Default::default())),
        plane,
    }
}

impl Line {
    /// Of so many projects, all of which want one.
    fn planes(&self, name: &str, n: usize, silent: bool) -> Vec<MailboxPlane> {
        let one = |i| MailboxPlane {
            mbx_id: format!("{name}-{i:03}"),
            silent: silent.then_some(Silent { at: 1, secs: 0 }),
            ..self.plane.clone()
        };
        (0..n).map(one).collect()
    }

    fn begin(&self, wanting: &[MailboxPlane], now: Instant) -> Vec<String> {
        let idle = |p: &&MailboxPlane| {
            let known = self.p.known.lock().unwrap();
            let k = known.get(&p.mbx_id);
            k.is_none_or(|k| k.now == Now::Idle && now >= k.next)
        };
        let due = wanting.iter().filter(idle).cloned().collect();
        let begun = self.p.first_in_line(due, &[], now);
        begun.into_iter().map(|p| p.mbx_id).collect()
    }

    fn ends(&self, mbx_ids: &[String]) {
        for mbx_id in mbx_ids {
            drop(Turn {
                known: &self.p.known,
                mbx_id,
            });
        }
    }
}

/// As after a restart: every project wants one at once.
#[test]
fn a_few_at_a_time_and_each_gets_its_turn() {
    let l = line();
    let all = l.planes("p", 5 * AT_ONCE, false);
    let mut now = Instant::now();
    let mut asked = Vec::new();
    for _ in 0..5 {
        let begun = l.begin(&all, now);
        assert_eq!(begun.len(), AT_ONCE);
        assert!(l.begin(&all, now).is_empty(), "all places are taken");
        // Each that ends makes room for one, once it has its answer.
        l.ends(&begun[1..]);
        let last = Turn {
            known: &l.p.known,
            mbx_id: &begun[0],
        };
        last.is(Now::Cleaned);
        std::mem::forget(last);
        asked.extend(begun);
        now += ROUND;
    }
    let mut each = asked.clone();
    each.sort();
    each.dedup();
    assert_eq!(each.len(), all.len(), "nobody twice before all had one");
    // Whoever is still being cleaned up in isn't asked beside it.
    now += Duration::from_secs(PROBE_EVERY_SECS);
    let cleaned = |i: &usize| i.is_multiple_of(AT_ONCE);
    let free = (0..asked.len()).filter(|i| !cleaned(i)).map(|i| &asked[i]);
    let free: Vec<_> = free.take(AT_ONCE).cloned().collect();
    assert_eq!(l.begin(&all, now), free);
}

/// More of those that said nothing than there are places: the others are asked at once.
#[test]
fn those_that_hang_wait_for_each_other() {
    let l = line();
    let now = Instant::now();
    let hang = l.planes("hang", 40, true);
    assert_eq!(l.begin(&hang, now).len(), SUSPECTS);
    let later = now + Duration::from_secs(PROBE_EVERY_SECS);
    let well = l.planes("well", 3, false);
    let all = [hang.clone(), well.clone()].concat();
    let begun = l.begin(&all, later);
    assert_eq!(begun, ["well-000", "well-001", "well-002"]);
    l.ends(&begun);
    // One that answers, and takes its time over it, is no better.
    let mut known = l.p.known.lock().unwrap();
    known.get_mut("well-001").unwrap().slow = true;
    drop(known);
    let later = later + Duration::from_secs(PROBE_EVERY_SECS);
    assert_eq!(l.begin(&well, later), ["well-000", "well-002"]);
}
