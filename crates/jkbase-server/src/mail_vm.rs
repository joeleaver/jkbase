//! The mail VM (`{id}.mail`, `docs/managed-mailboxes-design.md` §3): what a wake, a hibernate and
//! a server start ask about one.
//!
//! [`keeper`] is the loop that makes, changes and removes them; [`reconcile`] the one that gives those
//! that run the accounts the store has, and [`passwords`] what is done at one for app passwords.
//!
//! Every path that would start or keep one asks [`may_run`].

pub(crate) mod adopt;
mod after_restore;
mod boot;
pub(crate) mod deliver;
mod end;
pub(crate) mod export;
pub(crate) mod fence_loop;
mod forward;
pub(crate) mod keeper;
mod pace;
mod passwords;
pub(crate) mod places;
pub(crate) mod probe;
pub(crate) mod reconcile;
pub(crate) mod restore_mark;
pub(crate) mod restored;
mod room;
pub(crate) mod source;
mod stop;
mod upgrade;
mod versions;
pub(crate) mod watch;
pub(crate) mod wrong_passwords;
pub(crate) use end::{force_stop, self_fence};
pub(crate) use stop::teardown;

use crate::data_disk::close_pin;
use crate::platform::PlatformState;
use crate::tap::teardown_tap;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, anyhow, ensure};
use jkbase_common::mailbox::QUEUE_HELD_STATUS;
use jkbase_common::needs::{MAILBOXES, SERVER_CAPABILITIES};
use jkbase_common::vm_paths;
use jkbase_control::store::Store;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::sync::Mutex;
use tracing::error;

/// The mail server's name in the agent's health answer; `MAIL_SERVER_NAME` in jkbase-agent.
pub(crate) const HEALTH_NAME: &str = "stalwart.mail";

/// Whether this build can take mail for mailboxes.
pub(crate) fn available() -> bool {
    SERVER_CAPABILITIES.contains(&MAILBOXES)
}

/// Whether this server offers them, to projects, the edge and mail programs: once the operator has
/// given their VMs memory, and for good where the store knows of any. Those would lose their mail
/// to a `550` otherwise, so taking the memory away again only stops new ones. Until then nothing of
/// them shows, and nothing is made for them at the mail provider.
pub(crate) fn switched_on(store: &Store, budget_mib: u64) -> Result<bool> {
    Ok(available() && (budget_mib > 0 || store.knows_mailboxes()?))
}

/// Whether the project's mail VM may run now, asked by whatever starts one (first boot, wake) or
/// keeps one (re-adoption): the build's switch, then what the store says of the project, and that
/// the VM is on record as this plane's ([`Store::record_mail_vm`], which a first boot calls before
/// it asks). FAILS CLOSED.
///
/// Then its disk has to be this plane's too, whatever the store says: a store put back from a
/// backup may know less than the disk ([`places::check`]).
pub(crate) fn may_run(plat: &PlatformState, project_id: &str) -> Result<()> {
    let steps = plat.mail_steps.of(project_id);
    may_run_if(available(), &plat.store, &plat.data_dir, project_id, steps)
}

fn may_run_if(
    available: bool,
    store: &Store,
    data_dir: &Path,
    project_id: &str,
    steps: Option<u64>,
) -> Result<()> {
    ensure!(
        available,
        "managed mailboxes are not available; the mail VM of {project_id} may not run"
    );
    let plane = store.mail_vm_may_run(project_id)?;
    // Files in its places are then an earlier plane's, whatever the store has forgotten of that.
    ensure!(
        plane.vm_recorded,
        "the mail VM of {project_id} was never recorded"
    );
    places::check_for(data_dir, &plane, steps)
}

/// The size to boot the project's mail disk at: what its mailboxes' quotas ask for, or what it has
/// while the host has no room for more. Too small a disk serves; a VM kept down for it doesn't.
pub(crate) fn disk_mib(store: &Store, data_dir: &Path, project_id: &str) -> Result<u64> {
    let wanted = store
        .mail_disk_mib(project_id)
        .with_context(|| format!("no size for the mail disk of {project_id}"))?;
    let has = places::disk_mib(data_dir, project_id)?;
    match has.map(|has| (has, room::room_for(data_dir, wanted.saturating_sub(has)))) {
        Some((has, Err(e))) => {
            tracing::warn!(project = %project_id, error = %format!("{e:#}"), "mail disk stays as it is");
            Ok(has)
        }
        None | Some((_, Ok(()))) => Ok(wanted),
    }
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

/// The mail VM `id` may still run and shouldn't: at least nothing it sends arrives. Its slot and
/// fence stay. The error is told, not returned, for the caller has a worse one.
pub(crate) async fn cut_off(store: &Store, id: &str) {
    let slot = match store.get_vm_allocation(id) {
        Ok(Some(slot)) => slot,
        Ok(None) => return,
        Err(e) => {
            return error!(vm = %id, error = %e, "its slot can't be read, so it isn't cut off");
        }
    };
    #[cfg(test)]
    CUT_OFF.lock().unwrap().push(slot.tap_device.clone());
    if let Err(e) = teardown_tap(&slot.tap_device).await {
        error!(vm = %id, error = %e, "a mail VM that may still run can't be cut off");
    }
}

/// The TAPs that [`cut_off`] was to take down, of all tests of the process.
#[cfg(test)]
static CUT_OFF: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Kill what runs as `id` and prove it gone, or else cut it off. May take [`Launcher::reap`]'s whole
/// limit: never called with the platform lock held.
async fn prove_dead(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
) -> Result<(), String> {
    let dead = launcher.reap(id).await;
    if dead.is_err() {
        let store = platform.lock().await.store.clone();
        cut_off(&store, id).await;
    }
    dead
}

/// [`prove_dead`], and its disk written out: the loop of a mail disk stays pinned as long as its VM
/// may run, and closing the pin writes the pages. After an `Ok` its disk and slot may be let go,
/// under the platform lock too. The `Err` goes on from "the VM ...".
pub(crate) async fn prove_over(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
) -> Result<(), String> {
    let dead = prove_dead(platform, launcher, id).await;
    dead.map_err(|e| format!("can't be proven dead: {e}"))?;
    let disk = platform.lock().await.data_disk.clone();
    let written = close_pin(&disk, id).await;
    written.map_err(|e| format!("is dead, but its disk isn't written out: {e:#}"))
}

/// Before a mail VM gets its TAP and disk: nothing of an earlier one runs, and a disk kept because
/// that wasn't sure is let go.
pub(crate) async fn clear_earlier(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    vm: &VmGuard,
) -> Result<()> {
    let over = prove_over(platform, launcher, vm.id()).await;
    over.map_err(|e| anyhow!("an earlier {} {e}", vm.id()))?;
    end::free_disk(platform, vm).await
}

/// Whether the idle loop must leave this VM alone, beyond what [`crate::keep_warm::held_awake`]
/// answers for its client sessions.
///
/// TEMPORARY, the one place to change: nothing tells the host yet of a delivery in progress or of
/// mail waiting in the VM's own queue (PRs 5 and 6), and a VM put to sleep over either sends it
/// late or loses its body. So a mail VM is always taken to have one. When both can be asked, this
/// becomes that question; that the first boot is done, [`may_snapshot`] asks already.
pub(crate) fn never_idle(vm_id: &str) -> bool {
    match split_vm_id(vm_id).1 {
        VmRole::App | VmRole::Db => false,
        VmRole::Mail => true,
    }
}

/// Whether a server's stop sees to this VM after the others. A mail VM's end waits for a proof that
/// may not come; one whose turn never comes runs on, and is adopted.
pub(crate) fn goes_last(vm_id: &str) -> bool {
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

/// Whether the mail server that answers leaves its queue alone. The guest's word, and good for one
/// thing: to tell an agent that doesn't know how. What a restored disk sends the relay refuses.
fn holds_queue(health: &serde_json::Value) -> bool {
    let servers = health["servers"].as_array();
    servers.is_some_and(|servers| {
        let mut mail = servers.iter().filter(|s| s["name"] == HEALTH_NAME);
        mail.any(|s| s[QUEUE_HELD_STATUS] == true)
    })
}

#[cfg(test)]
mod end_tests;
#[cfg(test)]
pub(crate) mod onbox;
#[cfg(test)]
pub(crate) mod unproven_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::PlaneEnable;
    use serde_json::json;

    /// A project with mailboxes whose VM may run, but for the switch.
    fn shop() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let project = json!({"id": "shop", "name": "shop", "tenant_id": "t1", "created_at": 1});
        let project = serde_json::from_value(project).unwrap();
        store.create_project(&project).unwrap();
        store.approve_mail("shop", "", 1).unwrap();
        let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
        let on = store.enable_mailboxes("shop", "t1", share, 1).unwrap();
        assert!(matches!(on, PlaneEnable::Enabled(_)));
        (dir, store)
    }

    #[test]
    fn the_switch_the_store_and_the_record_must_all_say_yes() {
        let (_d, store) = shop();
        assert!(
            may_run_if(true, &store, _d.path(), "shop", None).is_err(),
            "not recorded"
        );
        let plane = store.mailbox_plane("shop").unwrap().unwrap();
        store.record_mail_vm(&plane).unwrap();
        assert!(
            may_run_if(true, &store, _d.path(), "shop", None).is_err(),
            "no marker"
        );
        places::claim(_d.path(), &plane, true).unwrap();
        may_run_if(true, &store, _d.path(), "shop", None).unwrap();
        assert!(may_run_if(false, &store, _d.path(), "shop", None).is_err());
        may_run(&PlatformState::for_test(_d.path(), store.clone()), "shop").unwrap();
        assert!(may_run_if(true, &store, _d.path(), "blog", None).is_err());
        store.revoke_mail("shop", "", 2).unwrap();
        assert!(may_run_if(true, &store, _d.path(), "shop", None).is_err());
    }

    #[test]
    fn no_memory_unless_the_operator_gives_some() {
        use clap::Parser;
        let base = ["jkbase-server", "--fc-dir", "/fc", "--agent-bin", "/agent"];
        let args = crate::cli::Args::try_parse_from(base).unwrap();
        assert_eq!(args.mail_vm_budget_mib, 0);
    }

    #[test]
    fn a_disk_has_the_stores_size_or_none() {
        let (_d, store) = shop();
        assert_eq!(disk_mib(&store, _d.path(), "shop").unwrap(), 512);
        assert!(disk_mib(&store, _d.path(), "blog").is_err());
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

    /// An older agent's answer hasn't got the word.
    #[test]
    fn only_a_mail_server_that_says_so_holds_its_queue() {
        let health = |name: &str, held: serde_json::Value| json!({"servers": [{"name": name, "running": true, "healthy": true, "queue_held": held}]});
        assert!(holds_queue(&health(HEALTH_NAME, json!(true))));
        assert!(!holds_queue(&health(HEALTH_NAME, json!(false))));
        assert!(!holds_queue(&health("web", json!(true))));
        let older = json!({"servers": [{"name": HEALTH_NAME, "running": true, "healthy": true}]});
        assert!(!holds_queue(&older) && !holds_queue(&json!(null)));
    }
}
