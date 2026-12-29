//! Bringing a plane's mail VM up from cold: its first boot, a retry, one for a larger disk or for
//! other facts. What differs from any wake is prepared here, the VM being down (whose the places
//! are, slot, image, room); then the ordinary wake starts it, in its jail and behind its fence. The VM's
//! lock is held from the stop to the wake's end: a deletion in between would remove what is prepared.

use super::{
    HEALTH_NAME, holds_queue, keeper::Keeper, mail_server_up, may_run, places, room::Reserved,
    source::SourceOffer, stop, watch,
};
use crate::agent_client::agent_health;
use crate::layer_plan::{self, LayerPlan};
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::VmGuard;
use crate::vm_ops::wake_locked;
use anyhow::{Result, anyhow, bail, ensure};
use jkbase_common::mailbox::MailboxFacts;
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, Store};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// From the agent's first answer to the mail server's. The first boot sets the server up.
const SERVER_WAIT: Duration = Duration::from_secs(300);
const SERVER_POLL: Duration = Duration::from_secs(1);

/// What the platform tells every mail VM.
#[derive(Clone)]
pub(crate) struct Platform {
    pub(crate) domain: String,
    pub(crate) source: SourceOffer,
}

impl Platform {
    /// For its VM with the layers of `plan`. `kept`: what its image says, if it has those layers.
    pub(super) fn facts(
        &self,
        store: &Store,
        plane: &MailboxPlane,
        plan: &LayerPlan,
        kept: Option<&MailboxFacts>,
    ) -> Result<MailboxFacts> {
        let secret = store.mail_management_secret(&plane.project_id, &plane.mbx_id)?;
        self.facts_with(secret.expose(), plane, plan, kept)
    }

    fn facts_with(
        &self,
        admin_secret: &str,
        plane: &MailboxPlane,
        plan: &LayerPlan,
        kept: Option<&MailboxFacts>,
    ) -> Result<MailboxFacts> {
        let source_url =
            self.source
                .address_or(plan, &plane.project_id, kept.map(|f| f.source_url.as_str()))?;
        Ok(MailboxFacts {
            // The name its clients connect to.
            hostname: format!("{}.mail.{}", plane.mbx_id, self.domain),
            source_url,
            admin_secret: admin_secret.to_string(),
            // Stays when the restore is through, or the VM would start once more for it.
            restored_at: plane.restore.as_ref().map(|r| r.restored_at),
            hold_queue: plane.in_restore(),
        })
    }
}

/// `Ok` once the mail server answers. After an `Err` nothing runs, or the disk is still held.
pub(super) async fn boot(k: &Keeper, plane: &MailboxPlane) -> Result<()> {
    let project = &plane.project_id;
    k.sessions.cut_vm(&vm_id(project, VmRole::Mail));
    let vm = stop::lock(&k.platform, project).await?;
    let vm = stop::stop_held(&k.platform, vm).await?;
    let up = start(k, plane, vm).await;
    let Err(why) = up else { return Ok(()) };
    match stop::stop(&k.platform, project).await {
        Ok(()) => Err(why),
        Err(e) => Err(why.context(format!("{e:#}; before that"))),
    }
}

/// The lock goes with the wake: a deletion needn't wait for the server's answer.
async fn start(k: &Keeper, plane: &MailboxPlane, vm: VmGuard) -> Result<()> {
    // Before the plane is looked at again: the project's incarnation that has it.
    let generation = {
        let plat = k.platform.lock().await;
        plat.store.project_generation(&plane.project_id)?
    };
    let (vm, _room) = prepare(k, plane, vm).await?;
    let ip = wake_locked(k.planes(), vm, generation)
        .await
        .map_err(|e| anyhow!("the VM didn't start: {e:?}"))?;
    server_answers(&k.platform, &plane.project_id, &ip, plane.in_restore()).await
}

/// Wait for the mail server of a VM that was just started. This holds one of the few places for a
/// boot, so it ends with the VM.
async fn server_answers(
    platform: &Mutex<PlatformState>,
    project: &str,
    ip: &str,
    held: bool,
) -> Result<()> {
    let id = vm_id(project, VmRole::Mail);
    let asked = Instant::now();
    loop {
        if let Some(health) = agent_health(ip).await
            && is_up(&health, held)?
        {
            return Ok(());
        }
        if asked.elapsed() > SERVER_WAIT {
            let why = match held {
                true => {
                    "; in a hold only this server's base image and a mail layer with the role start it"
                }
                false => "",
            };
            bail!(
                "{HEALTH_NAME} didn't answer within {} s{why}",
                SERVER_WAIT.as_secs()
            );
        }
        {
            let plat = platform.lock().await;
            ensure!(
                watch::is_up(&plat, &id),
                "the VM went down before {HEALTH_NAME} answered"
            );
            // Its plane was ended meanwhile.
            may_run(&plat, project)?;
        }
        tokio::time::sleep(SERVER_POLL).await;
    }
}

/// Whether the mail server answers. **In a restore's hold (`held`) one that doesn't hold its queue is
/// an error**, and is stopped for it. A second line: an agent from before the hold finds no facts
/// ([`MailboxFacts::HELD_FILE`]) and starts none.
fn is_up(health: &serde_json::Value, held: bool) -> Result<bool> {
    let up = mail_server_up(health);
    ensure!(
        !(up && held) || holds_queue(health),
        "the VM's agent can't hold a restored disk's queue: install this server's base image"
    );
    Ok(up)
}

/// The VM is down. In this order: on record, the marker, then what the marker is about. Returns the
/// room for a new disk, to be held until that is there. The lock is let go after the last write, also
/// when nobody waits for this any more.
async fn prepare(
    k: &Keeper,
    plane: &MailboxPlane,
    vm: VmGuard,
) -> Result<(VmGuard, Option<Reserved>)> {
    let (store, data_dir, steps) = {
        let plat = k.platform.lock().await;
        let steps = plat.mail_steps.of(&plane.project_id);
        (plat.store.clone(), plat.data_dir.clone(), steps)
    };
    // While its plane is there: one deleted from here on is for the end of the boot to find.
    let secret = store.mail_management_secret(&plane.project_id, &plane.mbx_id)?;
    let recorded = store.record_mail_vm(plane)?;
    places::claim(&data_dir, &recorded.plane, recorded.first)?;
    places::check_for(&data_dir, &recorded.plane, steps)?;
    // One that is there boots at the size it has if need be ([`super::disk_mib`]).
    let room = match places::disk_mib(&data_dir, &plane.project_id)? {
        Some(_) => None,
        None => {
            let mib = store.mail_disk_mib(&plane.project_id)?;
            Some(k.room.reserve(&data_dir, &plane.project_id, mib)?)
        }
    };
    let image = vm_paths::metadata_image(&data_dir, vm.id());
    let (source, layers, has) = (
        k.about.source.clone(),
        data_dir.join("baselayers"),
        image.clone(),
    );
    let (project, restored) = (plane.project_id.clone(), plane.in_restore());
    let read = move || {
        let (plan, kept) = source.layers(&layers, &has, &project, restored)?;
        anyhow::Ok((vm, plan, kept))
    };
    let (vm, plan, kept) = tokio::task::spawn_blocking(read).await??;
    let facts = (k.about).facts_with(secret.expose(), plane, &plan, kept.as_ref())?;
    let vm = tokio::task::spawn_blocking(move || {
        layer_plan::write_mail_image(&plan, &facts, &image).map(|()| vm)
    })
    .await??;
    k.platform.lock().await.allocate_vm(vm.id())?;
    Ok((vm, room))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail_vm::forward::tests::holds_the_lock_to_its_end;
    use crate::mail_vm::keeper::tests::rig;
    use crate::mail_vm::restored::tests::held_in;
    use crate::platform::VmLifecycle;

    /// A deletion that comes meanwhile would find no image yet, and leave one behind.
    #[test]
    fn the_image_is_written_under_the_lock_though_nobody_waits() {
        holds_the_lock_to_its_end(async |r, _, vm| {
            drop(prepare(&r.keeper, &r.plane(), vm).await);
        });
    }

    /// No upgrade could bring a held disk to them, and an old one may not know the hold.
    #[tokio::test]
    async fn a_restored_disk_starts_with_the_newest_layers_and_keeps_them() {
        use crate::layer_plan::{mail_layer_store as layer_store, newer_mail_layers};
        let r = held_in(rig()).await;
        let layers = r.dir.path().join("baselayers");
        let image = vm_paths::metadata_image(r.dir.path(), "shop.mail");
        layer_store(&layers, b"base", Some(b"one"), true);
        let plan = layer_plan::mail_plan(&layers, &image, false).unwrap();
        let facts = r
            .keeper
            .about
            .facts(&r.store, &r.plane(), &plan, None)
            .unwrap();
        layer_plan::write_mail_image(&plan, &facts, &image).unwrap();
        layer_store(&layers, b"base", Some(b"two"), true);
        assert!(newer_mail_layers(&layers, &image).unwrap().is_some());
        let prepared = async || {
            let vm = stop::lock(&r.keeper.platform, "shop").await.unwrap();
            drop(prepare(&r.keeper, &r.plane(), vm).await.unwrap());
            let facts = layer_plan::mail_facts_of(&image).unwrap().unwrap();
            assert!(newer_mail_layers(&layers, &image).unwrap().is_none());
            facts.hold_queue
        };
        let steps = r.permit().await.unwrap();
        // One this project may not run: it boots with those it has.
        let newest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(layers.join("platform.json")).unwrap()).unwrap();
        let newest = newest["runtimes"]["stalwart"]["file"].as_str().unwrap();
        let record = layers.join(newest).with_extension("source.json");
        let published = r#"{"version": "1.3.1", "commit": "", "published": true}"#;
        std::fs::write(&record, published).unwrap();
        let vm = stop::lock(&r.keeper.platform, "shop").await.unwrap();
        drop(prepare(&r.keeper, &r.plane(), vm).await.unwrap());
        assert!(newer_mail_layers(&layers, &image).unwrap().is_some());
        let held = layer_plan::mail_facts_of(&image).unwrap().unwrap();
        assert!(held.hold_queue && held.source_url == facts.source_url);
        std::fs::remove_file(&record).unwrap();

        assert!(prepared().await);
        crate::mail_vm::restored::finish(&r.keeper, &r.plane(), steps)
            .await
            .unwrap();
        assert!(!prepared().await);
    }

    #[test]
    fn a_server_that_sends_is_refused_in_a_hold_and_only_then() {
        let health = |server: serde_json::Value| {
            let mut s = serde_json::json!({"name": HEALTH_NAME, "running": true, "healthy": true});
            s.as_object_mut()
                .unwrap()
                .extend(server.as_object().unwrap().clone());
            serde_json::json!({ "servers": [s] })
        };
        let older = health(serde_json::json!({}));
        let holds = health(serde_json::json!({"queue_held": true}));
        let not_yet = health(serde_json::json!({"healthy": false}));
        assert!(is_up(&older, false).unwrap());
        assert!(is_up(&older, true).is_err());
        assert!(is_up(&holds, true).unwrap());
        assert!(!is_up(&not_yet, true).unwrap());
    }

    /// Put to sleep by the bandwidth cap, or stopped: five minutes for its server help nobody.
    #[tokio::test]
    async fn the_wait_for_the_server_ends_with_the_vm() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.redb")).unwrap();
        let platform = Mutex::new(PlatformState::for_test(dir.path(), store));
        for (state, up) in [
            (VmLifecycle::Running, true),
            (VmLifecycle::Hibernating, false),
            (VmLifecycle::Hibernated, false),
        ] {
            let mut plat = platform.lock().await;
            plat.vm_states.insert("shop.mail".into(), state);
            drop(plat);
            // Nobody listens there.
            let e = server_answers(&platform, "shop", "127.0.0.9", false).await;
            let e = e.unwrap_err().to_string();
            // One that is up may not run either, in a build without mailboxes.
            assert_eq!(e.contains("went down"), !up, "{state:?}: {e}");
        }
    }
}
