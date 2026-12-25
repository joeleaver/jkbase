//! P0-MBX-1 for as long as a mail VM runs: somebody may flush the host's tables under it.

use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::{assert_mail_fence, run_cmd};
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_lock::VmGuard;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::error;

const EVERY: Duration = Duration::from_secs(30);

pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let ids = running(&*platform.lock().await);
        for id in ids {
            let Some((_vm, tap)) = slot_of(&platform, &id).await else {
                continue;
            };
            let link = async |to: &str| run_cmd("ip", &["link", "set", &tap, to]).await;
            see_to(&id, &tap, assert_mail_fence(&tap).await, link).await;
        }
    }
}

/// The TAP of the mail VM `id`, if it runs and nobody is at it, and its lock, so that the slot doesn't
/// change hands between the look and the repair. One that is busy is starting, behind a fence just
/// made, or ending.
async fn slot_of(platform: &Mutex<PlatformState>, id: &str) -> Option<(VmGuard, String)> {
    let plat = platform.lock().await;
    let vm = plat.vm_locks.try_lock(id)?;
    if plat.vm_states.get(id) != Some(&VmLifecycle::Running) {
        return None;
    }
    let Ok(Some(slot)) = plat.store.get_vm_allocation(id) else {
        error!(vm = %id, "running mail VM has no slot on record; its fence is unchecked");
        return None;
    };
    Some((vm, slot.tap_device))
}

/// `fence`: whether something of it had to be put back, or why it can't be proven. `link` sets the
/// TAP up or down.
async fn see_to(
    id: &str,
    tap: &str,
    fence: Result<bool>,
    link: impl AsyncFnOnce(&'static str) -> Result<()>,
) {
    match fence {
        Ok(false) => {}
        Ok(true) => error!(vm = %id, %tap, "a running mail VM's fence was incomplete; put back"),
        Err(e) => {
            error!(vm = %id, %tap, error = %format!("{e:#}"),
                "a running mail VM's fence can't be proven; cutting it off");
            if let Err(e) = link("down").await {
                error!(vm = %id, %tap, error = %e, "nor can it be cut off");
            }
            return;
        }
    }
    // It may have been cut off in an earlier round.
    if let Err(e) = link("up").await {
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
    use jkbase_control::store::Store;

    #[tokio::test]
    async fn only_a_proven_fence_lets_the_tap_be_up() {
        let did = async |fence: Result<bool>| {
            let mut did = Vec::new();
            see_to("a.mail", "tap3", fence, async |to| {
                did.push(to);
                Ok(())
            })
            .await;
            did
        };
        assert_eq!(did(Ok(false)).await, ["up"]);
        assert_eq!(did(Ok(true)).await, ["up"], "put back");
        assert_eq!(did(Err(anyhow::anyhow!("no iptables"))).await, ["down"]);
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
