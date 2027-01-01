//! P0-MBX-1 for as long as a mail VM runs: somebody may flush the host's tables under it. P0-TAP with it
//! ([`none_ownerless`]); each start asks for itself besides.

use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::{assert_mail_fence, none_ownerless, run_cmd};
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_lock::VmGuard;
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::error;

const EVERY: Duration = Duration::from_secs(30);

/// What a look runs on the host.
trait Taps: Sync {
    /// Whether something of `tap`'s fence had to be put back, or why it can't be proven.
    fn fence(&self, tap: &str) -> impl Future<Output = Result<bool>> + Send;
    /// Set `tap` `up` or `down`.
    fn link(&self, tap: &str, to: &'static str) -> impl Future<Output = Result<()>> + Send;
}

struct HostTaps;

impl Taps for HostTaps {
    async fn fence(&self, tap: &str) -> Result<bool> {
        assert_mail_fence(tap).await
    }
    async fn link(&self, tap: &str, to: &'static str) -> Result<()> {
        run_cmd("ip", &["link", "set", tap, to]).await
    }
}

pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    loop {
        tokio::time::sleep(EVERY).await;
        round(&platform, &HostTaps).await;
        if let Err(e) = none_ownerless().await {
            error!(error = %format!("{e:#}"), "a slot's TAP has no owner");
        }
    }
}

/// Look at each fence. That runs commands of the host, so only the VM's own lock is held meanwhile:
/// every other VM's wake and deploy needs the platform's.
async fn round(platform: &Mutex<PlatformState>, taps: &impl Taps) {
    let ids = running(&*platform.lock().await);
    for id in ids {
        if let Some((_vm, tap)) = slot_of(platform, &id).await {
            see_to(&id, &tap, taps).await;
        }
    }
}

/// The TAP of the mail VM `id`, if it runs and nobody is at it, and its lock, so that the slot doesn't
/// change hands between the look and the repair. One that is busy is starting, behind a fence just
/// made, or ending. The guest runs on meanwhile, so the disk check needn't begin anew. A TAP that
/// is cut off stays down until the next round at least, so the check sees it and tells no hang.
async fn slot_of(platform: &Mutex<PlatformState>, id: &str) -> Option<(VmGuard, String)> {
    let plat = platform.lock().await;
    let vm = plat.vm_locks.try_look(id)?;
    if plat.vm_states.get(id) != Some(&VmLifecycle::Running) {
        return None;
    }
    let Ok(Some(slot)) = plat.store.get_vm_allocation(id) else {
        error!(vm = %id, "running mail VM has no slot on record; its fence is unchecked");
        return None;
    };
    Some((vm, slot.tap_device))
}

/// Only a proven fence lets the TAP be up.
async fn see_to(id: &str, tap: &str, taps: &impl Taps) {
    match taps.fence(tap).await {
        Ok(false) => {}
        Ok(true) => error!(vm = %id, %tap, "a running mail VM's fence was incomplete; put back"),
        Err(e) => {
            error!(vm = %id, %tap, error = %format!("{e:#}"),
                "a running mail VM's fence can't be proven; cutting it off");
            if let Err(e) = taps.link(tap, "down").await {
                error!(vm = %id, %tap, error = %e, "nor can it be cut off");
            }
            return;
        }
    }
    // It may have been cut off in an earlier round.
    if let Err(e) = taps.link(tap, "up").await {
        error!(vm = %id, %tap, error = %e, "a mail VM's TAP won't come up");
    }
}

fn running(plat: &PlatformState) -> Vec<String> {
    plat.vm_states
        .iter()
        .filter(|(id, state)| {
            **state == VmLifecycle::Running
                && match split_vm_id(id).1 {
                    VmRole::App | VmRole::Db => false,
                    VmRole::Mail => true,
                }
        })
        .map(|(id, _)| id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use jkbase_control::store::Store;

    /// `look` is called at every command.
    struct Fake<L> {
        proven: Option<bool>,
        did: std::sync::Mutex<Vec<&'static str>>,
        look: L,
    }

    impl<L: Fn() + Sync> Fake<L> {
        fn new(proven: Option<bool>, look: L) -> Self {
            Fake {
                proven,
                did: Default::default(),
                look,
            }
        }
        fn did(self) -> Vec<&'static str> {
            self.did.into_inner().unwrap()
        }
    }

    impl<L: Fn() + Sync> Taps for Fake<L> {
        async fn fence(&self, _: &str) -> Result<bool> {
            (self.look)();
            self.proven.context("no iptables")
        }
        async fn link(&self, _: &str, to: &'static str) -> Result<()> {
            (self.look)();
            self.did.lock().unwrap().push(to);
            Ok(())
        }
    }

    #[tokio::test]
    async fn only_a_proven_fence_lets_the_tap_be_up() {
        let did = async |proven| {
            let taps = Fake::new(proven, || ());
            see_to("a.mail", "tap3", &taps).await;
            taps.did()
        };
        assert_eq!(did(Some(false)).await, ["up"]);
        assert_eq!(did(Some(true)).await, ["up"], "put back");
        assert_eq!(did(None).await, ["down"]);
    }

    #[test]
    fn only_running_mail_vms_are_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store);
        for (id, state) in [
            ("a", VmLifecycle::Running),
            ("a.db", VmLifecycle::Running),
            ("a.mail", VmLifecycle::Running),
            ("b.mail", VmLifecycle::Hibernated),
        ] {
            plat.vm_states.insert(id.into(), state);
        }
        assert_eq!(running(&plat), ["a.mail"]);
    }

    /// The commands may take their time: other VMs wake and deploy meanwhile, and this one's slot
    /// stays its own.
    #[tokio::test]
    async fn a_look_holds_its_vm_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let slot = |o: u8| (format!("tap{o}"), format!("192.0.2.{o}"), "m".into());
        store.allocate_vm("a.mail", "", &slot).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store);
        plat.vm_states.insert("a.mail".into(), VmLifecycle::Running);
        let platform = Mutex::new(plat);
        let look = || {
            let plat = platform.try_lock().expect("the platform lock is held");
            let busy = plat.vm_locks.try_lock("a.mail").is_none();
            assert!(busy, "the slot may change hands");
            let is_taken = plat.vm_locks.is_taken("a.mail");
            assert!(!is_taken, "each round ends a disk check");
        };
        for (proven, does) in [(Some(false), "up"), (None, "down")] {
            let taps = Fake::new(proven, look);
            round(&platform, &taps).await;
            assert_eq!(taps.did(), [does]);
        }
    }

    /// Its slot may be going, or a new one coming.
    #[tokio::test]
    async fn a_busy_or_sleeping_one_is_left_and_one_looked_at_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let slot = |o: u8| (format!("tap{o}"), format!("192.0.2.{o}"), "m".into());
        store.allocate_vm("a.mail", "", &slot).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store);
        plat.vm_states.insert("a.mail".into(), VmLifecycle::Running);
        let locks = plat.vm_locks.clone();
        let platform = Mutex::new(plat);

        let busy = locks.try_lock("a.mail").unwrap();
        assert!(slot_of(&platform, "a.mail").await.is_none());
        drop(busy);
        let (vm, tap) = slot_of(&platform, "a.mail").await.unwrap();
        assert!(tap.starts_with("tap") && locks.try_lock("a.mail").is_none());
        drop(vm);
        let asleep = VmLifecycle::Hibernated;
        platform
            .lock()
            .await
            .vm_states
            .insert("a.mail".into(), asleep);
        assert!(slot_of(&platform, "a.mail").await.is_none());
    }
}
