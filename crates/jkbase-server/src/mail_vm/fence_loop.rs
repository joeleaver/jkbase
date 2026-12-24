//! P0-MBX-1 for as long as a mail VM runs: somebody may flush the host's tables under it.

use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::{assert_mail_fence, run_cmd};
use crate::vm_identity::{VmRole, split_vm_id};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::error;

const EVERY: Duration = Duration::from_secs(30);

pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    loop {
        tokio::time::sleep(EVERY).await;
        // Under the platform lock, so that no slot changes hands between the look and the repair.
        let plat = platform.lock().await;
        for id in running(&plat) {
            let Ok(Some(slot)) = plat.store.get_vm_allocation(&id) else {
                error!(vm = %id, "running mail VM has no slot on record; its fence is unchecked");
                continue;
            };
            let tap = &slot.tap_device;
            match assert_mail_fence(tap).await {
                Ok(false) => {}
                Ok(true) => {
                    error!(vm = %id, %tap, "a running mail VM's fence was incomplete; put back")
                }
                Err(e) => {
                    error!(vm = %id, %tap, error = %format!("{e:#}"),
                        "a running mail VM's fence can't be proven; cutting it off");
                    if let Err(e) = run_cmd("ip", &["link", "set", tap, "down"]).await {
                        error!(vm = %id, %tap, error = %e, "nor can it be cut off");
                    }
                    continue;
                }
            }
            // It may have been cut off in an earlier round.
            if let Err(e) = run_cmd("ip", &["link", "set", tap, "up"]).await {
                error!(vm = %id, %tap, error = %e, "a mail VM's TAP won't come up");
            }
        }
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
}
