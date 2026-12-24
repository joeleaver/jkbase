//! The mail VM (`{id}.mail`, `docs/managed-mailboxes-design.md` §3): what a wake, a hibernate and
//! a server start ask about one.
//!
//! **None can run yet.** [`may_run`] and [`disk_mib`] refuse until the gate and the disk sizing
//! exist; every path that would start or keep one asks them.

pub(crate) mod adopt;
pub(crate) mod fence_loop;

use crate::data_disk::release_data_disk;
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_launch::Launcher;
use anyhow::Result;
use jkbase_common::vm_paths;
use jkbase_control::store::Store;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::sync::Mutex;

/// The mail server's name in the agent's health answer; `MAIL_SERVER_NAME` in jkbase-agent.
const HEALTH_NAME: &str = "stalwart.mail";

/// Whether the project's mail VM may run now, asked by whatever starts one (first boot, wake) or
/// keeps one (re-adoption). FAILS CLOSED: nobody may until it answers from the build's switch, the
/// project's plane and its mail approval.
pub(crate) fn may_run(_store: &Store, project_id: &str) -> Result<()> {
    anyhow::bail!("managed mailboxes are not available; the mail VM of {project_id} may not run")
}

/// The size of the project's mail disk. FAILS CLOSED until it is worked out from the mailboxes'
/// quotas: a disk made too small is one mail can fill.
pub(crate) fn disk_mib(_store: &Store, project_id: &str) -> Result<u64> {
    anyhow::bail!("no size for the mail disk of {project_id} yet")
}

/// What a mail VM's snapshot is stamped with and compared to: its metadata image, byte for byte.
/// That holds the settings, the secret, and the layers by content address, and the guest has it
/// mapped, so RAM from over another image must not be resumed. `None` = no image: nothing to boot.
///
/// Replace the image only by a rename, and only while the VM is down.
pub(crate) fn image_version(data_dir: &Path, vm_id: &str) -> Option<u64> {
    let mut image = std::fs::File::open(vm_paths::metadata_image(data_dir, vm_id)).ok()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut image, &mut hash).ok()?;
    Some(u64::from_be_bytes(hash.finalize()[..8].try_into().ok()?))
}

/// Before a mail VM gets its TAP and disk: nothing of an earlier one runs, and a disk kept because
/// that wasn't sure is let go, with or without a lease still on it.
pub(crate) async fn clear_earlier(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
) -> Result<()> {
    launcher
        .reap(id)
        .await
        .map_err(|e| anyhow::anyhow!("an earlier {id} may still run: {e}"))?;
    let mut plat = platform.lock().await;
    if let Some(token) = plat.disk_tokens.remove(id) {
        let (disk, lease) = (plat.data_disk.clone(), plat.lease.clone());
        release_data_disk(&disk, &lease, id, token).await;
    } else {
        plat.data_disk.detach(id).await?;
    }
    Ok(())
}

/// Whether the idle loop must leave this VM alone. TEMPORARY, until the host can see a mail VM's
/// client sessions, deliveries and outbound queue: a mail VM is always taken to have one.
pub(crate) fn never_idle(vm_id: &str) -> bool {
    match split_vm_id(vm_id).1 {
        VmRole::App | VmRole::Db => false,
        VmRole::Mail => true,
    }
}

/// Whether the VM at `ip` may be snapshotted: a mail VM only once its mail server answers, for RAM
/// from the middle of a first boot holds a recovery administrator. `false` = stop it instead.
pub(crate) async fn may_snapshot(vm_id: &str, ip: &str) -> bool {
    match split_vm_id(vm_id).1 {
        VmRole::App | VmRole::Db => true,
        VmRole::Mail => crate::agent_client::agent_health(ip)
            .await
            .is_some_and(|h| mail_server_up(&h)),
    }
}

fn mail_server_up(health: &serde_json::Value) -> bool {
    health["servers"].as_array().is_some_and(|servers| {
        servers
            .iter()
            .any(|s| s["name"] == HEALTH_NAME && s["running"] == true && s["healthy"] == true)
    })
}

#[cfg(test)]
mod unproven_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn none_may_run_yet() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        assert!(may_run(&store, "shop").is_err());
        assert!(disk_mib(&store, "shop").is_err());
    }

    #[test]
    fn an_image_is_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let image = vm_paths::metadata_image(dir.path(), "shop.mail");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        assert_eq!(image_version(dir.path(), "shop.mail"), None);
        std::fs::write(&image, b"one").unwrap();
        let one = image_version(dir.path(), "shop.mail");
        assert!(one.is_some());
        assert_eq!(image_version(dir.path(), "shop.mail"), one);
        std::fs::write(&image, b"two").unwrap();
        assert_ne!(image_version(dir.path(), "shop.mail"), one);
    }

    #[test]
    fn the_idle_loop_leaves_only_mail_alone() {
        assert!(never_idle("shop.mail"));
        assert!(!never_idle("shop") && !never_idle("shop.db"));
    }

    #[test]
    fn only_a_mail_server_that_answers_counts() {
        let health = |name: &str, running: bool, healthy: bool| json!({"servers": [{"name": name, "running": running, "healthy": healthy}]});
        assert!(mail_server_up(&health(HEALTH_NAME, true, true)));
        assert!(!mail_server_up(&health(HEALTH_NAME, true, false)));
        assert!(!mail_server_up(&health(HEALTH_NAME, false, true)));
        assert!(!mail_server_up(&health("web", true, true)));
        assert!(!mail_server_up(&json!({"servers": []})));
        assert!(!mail_server_up(&json!(null)));
    }
}
