//! A mail VM whose process doesn't die, as with a disk whose I/O hangs, or whose disk isn't written out
//! once it is dead. Its jail's cgroup is one in a directory here, that can't be removed as long as the
//! test keeps something in it.

use super::end::{Then, end};
use super::unproven_tests::{Host, host, vm_of};
use super::*;
use crate::platform::VmLifecycle;
use crate::self_fence::self_fence_project;
use crate::teardown::force_stop_and_cleanup;
use crate::vm_end::clear_earlier;
use crate::vm_launch::Launcher;
use crate::vm_lock::VmLocks;
use crate::vm_retire::take_running;
use crate::wake::wake_project;
use jkbase_orch::vm::VmInstance;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

const ID: &str = "shop.mail";
const SECOND: Duration = Duration::from_secs(1);

/// `shop.mail` runs and hangs, or, once it [`dies_at_once`](Self::dies_at_once), its disk does.
struct Hangs {
    h: Host,
    leaf: PathBuf,
}

async fn hangs() -> Hangs {
    let h = host();
    let leaf = h.dir.path().join("cgroup/jkbase-mail/shop");
    std::fs::create_dir_all(leaf.join("held")).unwrap();
    h.holds(ID).await;
    let mut plat = h.platform.lock().await;
    plat.vm_states.insert(ID.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(ID);
    let slot = |o: u8| ("no-such-tap".into(), format!("192.0.2.{o}"), "m".into());
    plat.store.allocate_vm(ID, "", &slot).unwrap();
    drop(plat);
    Hangs { h, leaf }
}

impl Hangs {
    async fn locks(&self) -> VmLocks {
        self.h.platform.lock().await.vm_locks.clone()
    }

    /// What hangs hangs no more.
    fn dies(&self) {
        self.h.disk.stuck.store(false, Ordering::SeqCst);
        if self.leaf.exists() {
            std::fs::remove_dir_all(&self.leaf).unwrap();
        }
    }

    /// But its disk isn't written out, however long one waits (30 s).
    fn dies_at_once(&self) {
        self.dies();
        self.h.disk.stuck.store(true, Ordering::SeqCst);
        self.h.disk.pages.store(30_000, Ordering::SeqCst);
    }

    /// The VM's state, which nobody keeps from being read: a look that waited for the reap would
    /// find the lock free again and miss that it was held.
    async fn seen(&self) -> Option<VmLifecycle> {
        let state = timeout(SECOND, self.h.state(ID)).await;
        state.expect("the lock is held")
    }

    /// Another project's wake, which needs the platform lock.
    async fn another_wakes(&self) {
        let mut plat = self.h.platform.lock().await;
        plat.vm_states.insert("blog".into(), VmLifecycle::Running);
        // Never stopped, and dropping an adopted one doesn't kill it.
        let run = self.h.dir.path().join("run");
        let handle = VmInstance::adopt("blog", &run, std::process::id(), 0, None);
        plat.vms.insert("blog".into(), handle);
        drop(plat);
        let live = self.h.dir.path().join("hosting/blog/live");
        std::fs::create_dir_all(live).unwrap();
        let routes = jkbase_proxy::RoutingTable::default();
        let mut table = routes.write().await;
        table.insert(jkbase_common::routing::vm_key("blog"), "192.0.2.99".into());
        drop(table);
        let dir = self.h.dir.path();
        let logs = jkbase_control::logstore::LogStore::new(dir.join("logs"));
        let shipper = crate::log_shipper::LogShipper::new(logs, dir.join("cursors"));
        let platform = self.h.platform.clone();
        let woken = wake_project("blog", platform, routes, Default::default(), shipper).await;
        assert_eq!(woken.unwrap(), "192.0.2.99");
    }
}

/// Every way to bring one down.
#[tokio::test(start_paused = true)]
async fn while_one_hangs_the_others_go_on_and_its_disk_is_held() {
    let ways = [
        "stop",
        "removal",
        "deletion",
        "forced",
        "hibernate",
        "fence",
    ];
    for (way, dies_at_once) in ways.into_iter().flat_map(|w| [(w, false), (w, true)]) {
        let s = hangs().await;
        if dies_at_once {
            s.dies_at_once();
        }
        let platform = s.h.platform.clone();
        let ending = tokio::spawn(async move {
            match way {
                "stop" => drop(stop::stop(&platform, "shop").await),
                "removal" => {
                    let vm = vm_of(&platform, ID).await;
                    drop(end(&platform, &vm, None, Then::Removed).await)
                }
                "deletion" => drop(teardown(&platform, "shop").await),
                "forced" => {
                    let vm = vm_of(&platform, ID).await;
                    force_stop_and_cleanup(&vm, &platform, None).await
                }
                "hibernate" => {
                    let vm = vm_of(&platform, ID).await;
                    let mut plat = platform.lock().await;
                    let handle = take_running(&mut plat, &vm);
                    plat.vm_states.insert(ID.into(), VmLifecycle::Hibernating);
                    drop(plat);
                    force_stop_and_cleanup(&vm, &platform, handle).await;
                }
                _ => {
                    let token = platform.lock().await.disk_tokens[ID].clone();
                    let routes = Default::default();
                    let fenced = self_fence_project(&platform, &routes, ID, &token);
                    timeout(SECOND, fenced).await.expect("others wait for it");
                }
            }
        });
        // An agent that isn't there gets its time to write out, first.
        while s.seen().await == Some(VmLifecycle::Running) {
            sleep(SECOND / 10).await;
        }
        let mut seen = 0;
        while s.seen().await == Some(VmLifecycle::Hibernating) {
            timeout(SECOND, s.another_wakes())
                .await
                .unwrap_or_else(|_| panic!("{way}: the lock is held"));
            assert_eq!(s.h.detached(), 0, "{way}");
            assert!(s.locks().await.try_lock(ID).is_none(), "{way}: not held");
            seen += 1;
            sleep(SECOND).await;
        }
        assert!(seen > 20, "{way}: marked for {seen} s");
        ending.await.unwrap();
        // Not proven dead, or not written out, so nothing is let go and nothing starts.
        assert!(s.h.held(ID).await, "{way}");
        assert_eq!(s.h.detached(), 0, "{way}");
        let launcher = Launcher::of(&*s.h.platform.lock().await);
        let vm = vm_of(&s.h.platform, ID).await;
        let start = clear_earlier(&s.h.platform, &launcher, &vm).await;
        assert!(start.is_err() && s.h.detached() == 0, "{way}");

        s.dies();
        match way {
            // Its next start will do.
            "forced" | "hibernate" => {
                assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernated), "{way}");
                clear_earlier(&s.h.platform, &launcher, &vm).await.unwrap();
            }
            _ => {
                drop(vm);
                assert_eq!(s.h.state(ID).await, None, "{way}");
                stop::stop(&s.h.platform, "shop").await.unwrap();
            }
        }
        assert_eq!(s.h.detached(), 1, "{way}");
        assert!(!s.h.held(ID).await, "{way}");
        s.h.holds(ID).await; // the lease was released too
    }
}

/// Whoever asked for the end may go away: it is seen to all the same, and the mark goes.
#[tokio::test(start_paused = true)]
async fn an_end_nobody_waits_for_is_finished() {
    for dies in [true, false] {
        let s = hangs().await;
        // The agent that isn't there gets its time first.
        let stop = async {
            let stop = stop::stop(&s.h.platform, "shop");
            tokio::pin!(stop);
            while s.h.state(ID).await == Some(VmLifecycle::Running) {
                assert!(timeout(SECOND / 10, &mut stop).await.is_err());
            }
            assert!(timeout(SECOND, stop).await.is_err(), "dropped halfway");
        };
        stop.await;
        assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernating));
        if dies {
            s.dies();
        }
        s.h.settled(ID).await;
        assert_eq!(s.h.state(ID).await, None);
        drop(vm_of(&s.h.platform, ID).await); // to its last step
        assert_eq!(s.h.held(ID).await, !dies);
        assert_eq!(s.h.detached(), u32::from(dies));
    }
}

/// No other VM can be there by the time the old one is dead: its boot, a visitor or a second end waits
/// for the lock, which the end has to its last step.
#[tokio::test(start_paused = true)]
async fn nothing_begins_while_an_end_is_at_work() {
    let s = hangs().await;
    let platform = s.h.platform.clone();
    let ending = tokio::spawn(async move {
        let vm = vm_of(&platform, ID).await;
        end(&platform, &vm, None, Then::Removed).await
    });
    while s.seen().await == Some(VmLifecycle::Running) {
        sleep(SECOND / 100).await;
    }
    let locks = s.locks().await;
    let next = stop::lock(&s.h.platform, "shop");
    assert!(timeout(SECOND, next).await.is_err());
    s.dies();
    let _next = vm_of(&s.h.platform, ID).await;
    assert!(locks.try_lock(ID).is_none());
    // All of it is done: nothing that comes late can meet the next one's.
    assert_eq!(s.h.state(ID).await, None);
    assert!(!s.h.held(ID).await);
    let _ = ending.await.unwrap();
}

/// An end that panicked, or a boot, leaves no mark for ever: the next holder of the lock clears it. But
/// a disk that is held for want of a proof is no such leftover, or its next boot would wait for the
/// proof twice.
#[tokio::test(start_paused = true)]
async fn what_a_panic_leaves_is_cleared_and_a_kept_disk_is_none_of_it() {
    use crate::vm_retire::clear_leftover;
    let s = hangs().await;
    let vm = vm_of(&s.h.platform, ID).await;
    let set = async |state| {
        s.h.platform.lock().await.vm_states.insert(ID.into(), state);
    };
    set(VmLifecycle::Hibernated).await;
    let begun = Instant::now();
    clear_leftover(&s.h.platform, &vm).await;
    assert!(begun.elapsed() < SECOND && s.h.held(ID).await);

    s.dies();
    for state in [VmLifecycle::Hibernating, VmLifecycle::Waking] {
        set(state).await;
        clear_leftover(&s.h.platform, &vm).await;
        assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernated));
        assert!(!s.h.held(ID).await);
        s.h.holds(ID).await;
    }
}

/// While somebody else has the VM, a lost lease still stops its writes, and its end is for later.
#[tokio::test(start_paused = true)]
async fn a_busy_ones_fence_waits_for_nobody() {
    use crate::self_fence::Fenced;
    let s = hangs().await;
    let token = s.h.platform.lock().await.disk_tokens[ID].clone();
    let routes = Default::default();
    let fence = async || self_fence_project(&s.h.platform, &routes, ID, &token).await;
    let vm = vm_of(&s.h.platform, ID).await;
    assert_eq!(timeout(SECOND, fence()).await.unwrap(), Fenced::KilledOnly);
    assert!(s.h.held(ID).await);
    drop(vm);
    s.dies();
    assert_eq!(fence().await, Fenced::Settled);
    s.h.settled(ID).await;
    drop(vm_of(&s.h.platform, ID).await);
    assert!(!s.h.held(ID).await);
    assert_eq!(fence().await, Fenced::Settled, "and again: nothing to do");
}

/// A deletion dropped while it lets the disk go: the lease must not be lost with it.
#[tokio::test(start_paused = true)]
async fn a_dropped_end_still_lets_the_disk_go() {
    let s = hangs().await;
    s.dies();
    s.h.platform.lock().await.vm_states.remove(ID);
    s.h.disk.slow.store(5, Ordering::SeqCst);
    let stop = stop::stop(&s.h.platform, "shop");
    assert!(timeout(SECOND, stop).await.is_err(), "dropped halfway");
    sleep(10 * SECOND).await;
    assert_eq!(s.h.detached(), 1);
    s.h.holds(ID).await;
}

/// The next server's start: what a crash in the middle of an end leaves. It isn't held up, and the
/// one that hangs is no hindrance to another's end.
#[tokio::test(start_paused = true)]
async fn a_start_goes_on_beside_one_that_hangs() {
    let s = hangs().await;
    s.h.platform.lock().await.vm_states.clear();
    let blog = s.h.dir.path().join("mail/jail/firecracker/blog");
    std::fs::create_dir_all(blog.join("root")).unwrap();
    let begun = Instant::now();
    crate::adoption::adopt_or_reap(&s.h.platform, &Default::default(), &Default::default()).await;
    assert!(begun.elapsed() < 10 * SECOND);
    assert!(!blog.exists(), "the other one is reaped");
    assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernating));
    timeout(SECOND, s.another_wakes()).await.unwrap();
    s.dies();
    s.h.settled(ID).await;
    drop(vm_of(&s.h.platform, ID).await);
    assert!(!s.h.held(ID).await);
}
