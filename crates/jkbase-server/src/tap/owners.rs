//! Whom a slot's TAP belongs to.
//!
//! P0-TAP: every slot's TAP is made for one uid, which the VM's role and kind decide ([`wanted`]), and a
//! start keeps the one it finds only if it is that uid's. No VM is launched while an idle one has no owner.
//! One that a VM runs on can't be opened a second time, so it isn't looked for here.

use super::{tap_identity, teardown_tap};
use crate::vm_identity::VmRole;
use crate::vm_launch::{Kind, earlier, jail_uid};
use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{error, info};

const NET: &str = "/sys/class/net";
/// Held while a TAP is made, and from the last look at one without an owner to its removal: what is removed
/// is never one that a start has made in its stead.
pub(super) static MAKING: Mutex<()> = Mutex::const_new(());
/// `ip tuntap add` names the owner only after the TAP is there. Another process may run it.
const BEING_MADE: Duration = Duration::from_millis(50);
const LOOKS: u32 = 6;

/// The uid the TAP of a VM of `role` and `kind` in the slot of `tap` belongs to.
pub(super) fn wanted(tap: &str, role: VmRole, kind: Kind) -> Result<u32> {
    match kind {
        Kind::Current => jail_uid(role, tap),
        Kind::Earlier => {
            ensure!(
                role != VmRole::Mail,
                "a mail VM is never of the earlier kind"
            );
            Ok(earlier::known_ids().0)
        }
    }
}

/// The uid a TAP was made for, `None` if there is no such TAP or it was made for nobody.
pub(super) fn tap_owner(tap: &str) -> Option<u32> {
    owner_in(Path::new(NET), tap)
}

fn owner_in(net: &Path, tap: &str) -> Option<u32> {
    let owner = std::fs::read_to_string(net.join(tap).join("owner")).ok()?;
    // The kernel writes -1 for none.
    owner.trim().parse().ok()
}

/// The slots' TAPs in `net` that no VM is on and that belong to nobody.
fn ownerless(net: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(net).with_context(|| net.display().to_string())? {
        let Ok(tap) = entry?.file_name().into_string() else {
            continue;
        };
        if tap_identity(&tap).is_some() && is_ownerless(net, &tap) {
            found.push(tap);
        }
    }
    Ok(found)
}

/// Whether `tap` is there, no VM is on it and it belongs to nobody.
fn is_ownerless(net: &Path, tap: &str) -> bool {
    if owner_in(net, tap).is_some() {
        return false;
    }
    // Can't be read while the link is down.
    let carrier = std::fs::read_to_string(net.join(tap).join("carrier"));
    let in_use = carrier.is_ok_and(|c| c.trim() == "1");
    // It may be gone by now.
    !in_use && net.join(tap).exists()
}

/// Remove the slots' TAPs that no VM is on and that belong to nobody: the next start in the slot makes its
/// own. `Err` if one stays, and then no VM may be launched.
pub(crate) async fn none_ownerless() -> Result<()> {
    let mut before = Vec::new();
    for look in 0..LOOKS {
        if look > 0 {
            tokio::time::sleep(BEING_MADE).await;
        }
        let now = ownerless(Path::new(NET))?;
        if now.is_empty() {
            return Ok(());
        }
        // Seen twice, it isn't just being made.
        for tap in now.iter().filter(|tap| before.contains(*tap)) {
            let _making = MAKING.lock().await;
            if !is_ownerless(Path::new(NET), tap) {
                continue;
            }
            match teardown_tap(tap).await {
                Ok(()) => info!(%tap, "a slot's TAP without an owner is removed"),
                Err(e) => {
                    error!(%tap, error = %e, "a slot's TAP without an owner can't be removed")
                }
            }
        }
        before = now;
    }
    let left = ownerless(Path::new(NET))?;
    ensure!(left.is_empty(), "slots' TAPs without an owner: {left:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_belongs_to_whom_role_and_kind_say() {
        for role in [VmRole::App, VmRole::Db] {
            assert_eq!(wanted("tap5", role, Kind::Current).unwrap(), 210_007);
            assert_eq!(
                wanted("tap5", role, Kind::Earlier).unwrap(),
                earlier::known_ids().0
            );
        }
        let mail = wanted("tap5", VmRole::Mail, Kind::Current).unwrap();
        assert_eq!(mail, 200_007);
        assert!(wanted("tap5", VmRole::Mail, Kind::Earlier).is_err());
        assert!(wanted("eth0", VmRole::App, Kind::Current).is_err());
    }

    /// One in use is left alone, and so is what is no slot's.
    #[test]
    fn only_idle_slot_taps_of_nobody_are_found() {
        let net = tempfile::tempdir().unwrap();
        let tap = |name: &str, owner: &str, carrier: Option<&str>| {
            let dir = net.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("owner"), owner).unwrap();
            if let Some(carrier) = carrier {
                std::fs::write(dir.join("carrier"), carrier).unwrap();
            }
        };
        tap("tap0", "-1\n", Some("1\n"));
        tap("tap1", "-1\n", Some("0\n"));
        tap("tap2", "-1\n", None);
        tap("tap3", "0\n", Some("0\n"));
        tap("tap4", "210006\n", Some("0\n"));
        tap("tap253", "-1\n", Some("0\n"));
        tap("jktap0", "-1\n", Some("0\n"));
        let mut found = ownerless(net.path()).unwrap();
        found.sort();
        assert_eq!(found, ["tap1", "tap2"]);
        assert_eq!(owner_in(net.path(), "tap0"), None);
        assert_eq!(owner_in(net.path(), "tap3"), Some(0));
        assert_eq!(owner_in(net.path(), "tap4"), Some(210_006));
        assert!(ownerless(&net.path().join("none")).is_err());
    }
}
