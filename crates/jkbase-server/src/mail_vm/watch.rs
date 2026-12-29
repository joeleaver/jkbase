//! Whether a mail VM that should be running is. Its Firecracker may have died or its guest hang,
//! and nothing else would notice: an app's next request does, but mail only stays away.
//!
//! The answer is the guest's, so it decides about nothing but this VM: it lives on, or is started
//! again from cold. Whether it hangs on its disk is told by the disk health check, which asks for
//! that and has milder steps to try first.

use crate::agent_client::agent_health;
use crate::platform::{PlatformState, VmLifecycle};
use tokio::sync::Mutex;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// Not running by the platform's own account, or another VM by now: no business of ours. Or cut
    /// off by [`super::fence_loop`], so that it can't answer: a new one would need the same fence,
    /// which can't be proven just now, while this one goes on as soon as it can.
    Rests,
    Answers,
    Silent,
    /// It answers, but not for its disk, and the disk check has no step left for it.
    DiskHangs,
    /// Its process is gone.
    Dead,
}

pub(super) async fn look(platform: &Mutex<PlatformState>, id: &str) -> Seen {
    let answers = async |ip: &str| agent_health(ip).await.is_some();
    look_with(platform, id, is_down, answers).await
}

/// Whether `id` runs by the platform's account, and its process lives.
pub(super) fn is_up(plat: &PlatformState, id: &str) -> bool {
    plat.vm_states.get(id) == Some(&VmLifecycle::Running)
        && !plat.vms.get(id).is_some_and(|vm| gone(vm.pid()))
}

/// Whether the TAP is there, but down. One that isn't there never comes back by itself.
pub(crate) fn is_down(tap: &str) -> bool {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{tap}/flags"));
    flags.is_ok_and(|f| !says_up(&f))
}

/// `IFF_UP` in what sysfs says of a device. What can't be read counts as up: it is then asked.
fn says_up(flags: &str) -> bool {
    let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16);
    !flags.is_ok_and(|f| f & 1 == 0)
}

async fn look_with(
    platform: &Mutex<PlatformState>,
    id: &str,
    cut_off: impl FnOnce(&str) -> bool,
    answers: impl AsyncFnOnce(&str) -> bool,
) -> Seen {
    let running = |plat: &PlatformState| plat.vm_states.get(id) == Some(&VmLifecycle::Running);
    let (ip, incarnation) = {
        let plat = platform.lock().await;
        if !running(&plat) {
            return Seen::Rests;
        }
        if !is_up(&plat, id) {
            return Seen::Dead;
        }
        let slot = plat.store.get_vm_allocation(id).ok().flatten();
        if slot.as_ref().is_some_and(|s| cut_off(&s.tap_device)) {
            return Seen::Rests;
        }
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
        true if !answered => Seen::Silent,
        true if incarnation.is_some_and(|n| plat.disk_checks.is_left_hung(id, n)) => {
            Seen::DiskHangs
        }
        true => Seen::Answers,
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
            let seen = look_with(&plat, ID, |_| false, async |_| panic!("asked")).await;
            assert_eq!(seen, Seen::Rests, "{state:?}");
        }
        plat.lock()
            .await
            .vm_states
            .insert(ID.into(), VmLifecycle::Running);
        let at = async |ip: &str| ip == "192.0.2.2";
        assert_eq!(look_with(&plat, ID, |_| false, at).await, Seen::Answers);
        assert_eq!(
            look_with(&plat, ID, |_| false, async |_| false).await,
            Seen::Silent
        );
    }

    /// The disk check says it, of this very VM. Its silence is taken as silence all the same.
    #[tokio::test]
    async fn one_that_answers_may_hang_on_its_disk() {
        let (_d, plat) = platform();
        let n = {
            let mut p = plat.lock().await;
            p.vm_states.insert(ID.into(), VmLifecycle::Running);
            p.vm_incarnations.commit(ID);
            let n = p.vm_incarnations.current(ID).unwrap();
            p.disk_checks.leave_hung(ID, n);
            n
        };
        let look = async |answers| look_with(&plat, ID, |_| false, async |_: &str| answers).await;
        assert_eq!(look(true).await, Seen::DiskHangs);
        assert_eq!(look(false).await, Seen::Silent);
        plat.lock().await.disk_checks.leave_hung(ID, n + 1);
        assert_eq!(look(true).await, Seen::Answers);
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
        assert_eq!(look_with(&plat, ID, |_| false, sleeps).await, Seen::Rests);
        run().await;
        let replaced = async |_: &str| {
            run().await;
            false
        };
        assert_eq!(look_with(&plat, ID, |_| false, replaced).await, Seen::Rests);
    }

    #[tokio::test]
    async fn one_the_fence_loop_cut_off_isnt_silent() {
        let (_d, plat) = platform();
        let mut p = plat.lock().await;
        p.vm_states.insert(ID.into(), VmLifecycle::Running);
        drop(p);
        let down = |tap: &str| tap == "tap2";
        let seen = look_with(&plat, ID, down, async |_| panic!("asked")).await;
        assert_eq!(seen, Seen::Rests);
        assert!(!says_up("0x1002\n") && says_up("0x1003\n") && says_up("?"));
        // Every host has this one, and it is up; the other one isn't there.
        assert!(!is_down("lo") && !is_down("no-such-tap"));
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
