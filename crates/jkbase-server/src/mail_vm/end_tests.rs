//! A mail VM whose process doesn't die, as with a disk whose I/O hangs, or whose disk isn't written out
//! once it is dead. Its jail's cgroup is one in a directory here, that can't be removed as long as the
//! test keeps something in it.

use super::end::{Then, begin, end};
use super::unproven_tests::{Host, host};
use super::*;
use crate::ha_lease::self_fence_project;
use crate::platform::VmLifecycle;
use crate::teardown::force_stop_and_cleanup;
use crate::wake_vm::wake_project_inner;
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
        drop(plat);
        let routes = jkbase_proxy::RoutingTable::default();
        let mut table = routes.write().await;
        table.insert(jkbase_common::routing::vm_key("blog"), "192.0.2.99".into());
        drop(table);
        let dir = self.h.dir.path();
        let logs = jkbase_control::logstore::LogStore::new(dir.join("logs"));
        let shipper = crate::log_shipper::LogShipper::new(logs, dir.join("cursors"));
        let platform = self.h.platform.clone();
        let woken = wake_project_inner("blog", platform, routes, Default::default(), shipper).await;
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
                "removal" => drop(end(&platform, ID, Then::Removed).await),
                "deletion" => drop(teardown(&platform, "shop").await),
                "forced" => force_stop_and_cleanup(ID, &platform, None).await,
                "hibernate" => {
                    let mut plat = platform.lock().await;
                    let n = plat.vm_incarnations.capture(ID);
                    plat.vm_states.insert(ID.into(), VmLifecycle::Hibernating);
                    drop(plat);
                    force_stop_and_cleanup(ID, &platform, Some(n)).await;
                }
                _ => {
                    let token = platform.lock().await.disk_tokens[ID].clone();
                    let fenced = self_fence_project(&platform, ID, &token);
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
            seen += 1;
            sleep(SECOND).await;
        }
        assert!(seen > 20, "{way}: marked for {seen} s");
        ending.await.unwrap();
        // Not proven dead, or not written out, so nothing is let go and nothing starts.
        assert_eq!(s.h.held(ID).await, way != "fence", "{way}");
        assert_eq!(s.h.detached(), 0, "{way}");
        let launcher = Launcher::of(&*s.h.platform.lock().await);
        let start = clear_earlier(&s.h.platform, &launcher, ID).await;
        assert!(start.is_err() && s.h.detached() == 0, "{way}");

        s.dies();
        match way {
            // Its next start will do.
            "forced" | "hibernate" => {
                assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernated), "{way}");
                clear_earlier(&s.h.platform, &launcher, ID).await.unwrap();
            }
            _ => {
                assert_eq!(s.h.state(ID).await, None, "{way}");
                stop::stop(&s.h.platform, "shop").await.unwrap();
            }
        }
        assert_eq!(s.h.detached(), 1, "{way}");
        assert!(!s.h.held(ID).await, "{way}");
        if way != "fence" {
            s.h.holds(ID).await; // the lease was released too
        }
    }
}

/// Whoever asked for the end may go away: it is seen to all the same, and the mark goes.
#[tokio::test(start_paused = true)]
async fn an_end_nobody_waits_for_is_finished() {
    for dies in [true, false] {
        let s = hangs().await;
        let stop = end(&s.h.platform, ID, Then::Down);
        assert!(timeout(SECOND, stop).await.is_err(), "dropped halfway");
        assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernating));
        if dies {
            s.dies();
        }
        s.h.settled(ID).await;
        assert_eq!(s.h.state(ID).await, None);
        assert_eq!(s.h.held(ID).await, !dies);
        assert_eq!(s.h.detached(), u32::from(dies));
    }
}

/// Another VM is there by the time the old one is dead: its disk and state aren't touched.
#[tokio::test(start_paused = true)]
async fn an_end_that_comes_late_leaves_the_next_vm_alone() {
    let s = hangs().await;
    let ending = begin(
        &s.h.platform,
        &mut *s.h.platform.lock().await,
        ID,
        Then::Removed,
    );
    sleep(SECOND).await;
    let mut plat = s.h.platform.lock().await;
    plat.vm_incarnations.commit(ID);
    plat.vm_states.insert(ID.into(), VmLifecycle::Running);
    drop(plat);
    s.dies();
    assert!(ending.await.unwrap().is_err());
    assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Running));
    assert!(s.h.held(ID).await);
    let plat = s.h.platform.lock().await;
    assert!(plat.store.get_vm_allocation(ID).unwrap().is_some());
}

/// Its caller dropped while an earlier disk is let go: the lease must not be lost with it.
#[tokio::test(start_paused = true)]
async fn a_dropped_caller_still_lets_the_old_disk_go() {
    let s = hangs().await;
    s.dies();
    s.h.disk.slow.store(5, Ordering::SeqCst);
    let launcher = Launcher::of(&*s.h.platform.lock().await);
    let clear = clear_earlier(&s.h.platform, &launcher, ID);
    assert!(timeout(SECOND, clear).await.is_err(), "dropped halfway");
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
    adopt::adopt_or_reap(&s.h.platform, &Default::default(), &Default::default()).await;
    assert!(begun.elapsed() < 10 * SECOND);
    assert!(!blog.exists(), "the other one is reaped");
    assert_eq!(s.h.state(ID).await, Some(VmLifecycle::Hibernating));
    timeout(SECOND, s.another_wakes()).await.unwrap();
    s.dies();
    s.h.settled(ID).await;
    assert!(!s.h.held(ID).await);
}
