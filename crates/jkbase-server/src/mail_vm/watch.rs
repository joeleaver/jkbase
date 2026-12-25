//! Whether a mail VM that should be running is. Its Firecracker may have died or its guest hang,
//! and nothing else would notice: an app's next request does, but mail only stays away.
//!
//! The answer is the guest's, so it decides about nothing but this VM: it lives on, or is started
//! again from cold.

use crate::agent_client::agent_health;
use crate::platform::{PlatformState, VmLifecycle};
use tokio::sync::Mutex;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// Not running by the platform's own account, or another VM by now: no business of ours.
    Rests,
    Answers,
    Silent,
    /// Its process is gone.
    Dead,
}

pub(super) async fn look(platform: &Mutex<PlatformState>, id: &str) -> Seen {
    look_with(platform, id, async |ip| agent_health(ip).await.is_some()).await
}

async fn look_with(
    platform: &Mutex<PlatformState>,
    id: &str,
    answers: impl AsyncFnOnce(&str) -> bool,
) -> Seen {
    let running = |plat: &PlatformState| plat.vm_states.get(id) == Some(&VmLifecycle::Running);
    let (ip, incarnation) = {
        let plat = platform.lock().await;
        if !running(&plat) {
            return Seen::Rests;
        }
        if plat.vms.get(id).is_some_and(|vm| gone(vm.pid())) {
            return Seen::Dead;
        }
        let slot = plat.store.get_vm_allocation(id).ok().flatten();
        (slot.map(|s| s.ip), plat.vm_incarnations.current(id))
    };
    // Without a slot it has no network either.
    let answered = match ip {
        Some(ip) => answers(&ip).await,
        None => false,
    };
    // Asked without the lock: it may have been put to sleep, or replaced, meanwhile.
    let plat = platform.lock().await;
    match running(&plat) && plat.vm_incarnations.current(id) == incarnation {
        false => Seen::Rests,
        true if answered => Seen::Answers,
        true => Seen::Silent,
    }
}

/// Whether the process is no more. A child nobody waited for yet is a zombie. A number given to
/// another process meanwhile passes here, and the silence tells.
fn gone(pid: Option<u32>) -> bool {
    let Some(pid) = pid else { return true };
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // After the name, which is in parentheses and may hold any others.
        Ok(stat) => stat
            .rsplit_once(')')
            .is_none_or(|(_, rest)| matches!(rest.trim_start().chars().next(), Some('Z' | 'X'))),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::Store;

    const ID: &str = "shop.mail";

    fn platform() -> (tempfile::TempDir, Mutex<PlatformState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let slot = |o: u8| (format!("tap{o}"), format!("192.0.2.{o}"), format!("m{o}"));
        store.allocate_vm(ID, "", &slot).unwrap();
        let plat = PlatformState::for_test(dir.path(), store);
        (dir, Mutex::new(plat))
    }

    #[tokio::test]
    async fn only_a_running_one_is_asked() {
        let (_d, plat) = platform();
        let asleep = [
            None,
            Some(VmLifecycle::Hibernated),
            Some(VmLifecycle::Waking),
            Some(VmLifecycle::Hibernating),
        ];
        for state in asleep {
            {
                let mut p = plat.lock().await;
                p.vm_states.remove(ID);
                p.vm_states.extend(state.map(|s| (ID.to_string(), s)));
            }
            let seen = look_with(&plat, ID, async |_| panic!("asked")).await;
            assert_eq!(seen, Seen::Rests, "{state:?}");
        }
        plat.lock()
            .await
            .vm_states
            .insert(ID.into(), VmLifecycle::Running);
        let at = async |ip: &str| ip == "192.0.2.2";
        assert_eq!(look_with(&plat, ID, at).await, Seen::Answers);
        assert_eq!(look_with(&plat, ID, async |_| false).await, Seen::Silent);
    }

    /// Put to sleep, or replaced, while it was asked.
    #[tokio::test]
    async fn silence_of_one_that_isnt_that_vm_any_more_is_none() {
        let (_d, plat) = platform();
        let run = async || {
            let mut p = plat.lock().await;
            p.vm_states.insert(ID.into(), VmLifecycle::Running);
            p.vm_incarnations.commit(ID);
        };
        run().await;
        let sleeps = async |_: &str| {
            let mut p = plat.lock().await;
            p.vm_states.insert(ID.into(), VmLifecycle::Hibernating);
            false
        };
        assert_eq!(look_with(&plat, ID, sleeps).await, Seen::Rests);
        run().await;
        let replaced = async |_: &str| {
            run().await;
            false
        };
        assert_eq!(look_with(&plat, ID, replaced).await, Seen::Rests);
    }

    #[test]
    fn a_process_nobody_waited_for_is_gone_too() {
        assert!(gone(None));
        assert!(!gone(Some(std::process::id())));
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        assert!(!gone(Some(child.id())));
        child.kill().unwrap();
        let begun = std::time::Instant::now();
        while !gone(Some(child.id())) {
            let waited = begun.elapsed();
            assert!(waited.as_secs() < 10, "a zombie passes for alive");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert!(gone(Some(child.id())));
    }
}
