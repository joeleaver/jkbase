//! Bringing a plane's mail VM up from cold: its first boot, a retry, one for a larger disk or for
//! other facts. What differs from any wake is prepared here, the VM being down (whose the places
//! are, slot, image, room); then the ordinary wake starts it, in its jail and behind its fence.

use super::{HEALTH_NAME, keeper::Keeper, may_run, may_snapshot, places, room::Reserved, stop};
use crate::layer_plan;
use crate::vm_identity::{VmRole, vm_id};
use crate::wake::wake_project;
use anyhow::{Context, Result, anyhow, bail};
use jkbase_common::mailbox::MailboxFacts;
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, Store};
use std::time::Duration;
use tokio::time::Instant;

/// From the agent's first answer to the mail server's. The first boot sets the server up.
const SERVER_WAIT: Duration = Duration::from_secs(300);
const SERVER_POLL: Duration = Duration::from_secs(1);

/// What the platform tells every mail VM.
#[derive(Clone)]
pub(crate) struct Platform {
    pub(crate) domain: String,
    pub(crate) source_url: Option<String>,
}

impl Platform {
    pub(super) fn facts(&self, store: &Store, plane: &MailboxPlane) -> Result<MailboxFacts> {
        let source_url = self
            .source_url
            .clone()
            .context("the server has no --mail-source-url")?;
        let secret = store.mail_management_secret(&plane.project_id, &plane.mbx_id)?;
        Ok(MailboxFacts {
            // The name its clients connect to.
            hostname: format!("{}.mail.{}", plane.mbx_id, self.domain),
            source_url,
            admin_secret: secret.expose().to_string(),
            restored_at: None, // a restore's to say
        })
    }
}

/// `Ok` once the mail server answers. After an `Err` nothing runs, or the disk is still held.
pub(super) async fn boot(k: &Keeper, plane: &MailboxPlane) -> Result<()> {
    let project = &plane.project_id;
    k.sessions.cut_vm(&vm_id(project, VmRole::Mail));
    stop::stop(&k.platform, project).await?;
    let up = start(k, plane).await;
    let Err(why) = up else { return Ok(()) };
    match stop::stop(&k.platform, project).await {
        Ok(()) => Err(why),
        Err(e) => Err(why.context(format!("{e:#}; before that"))),
    }
}

async fn start(k: &Keeper, plane: &MailboxPlane) -> Result<()> {
    let id = vm_id(&plane.project_id, VmRole::Mail);
    let _room = prepare(k, plane, &id).await?;
    let ip = wake_project(
        &id,
        k.platform.clone(),
        k.routing.clone(),
        k.domains.clone(),
        k.shipper.clone(),
    )
    .await
    .map_err(|e| anyhow!("the VM didn't start: {e:?}"))?;
    let asked = Instant::now();
    while !may_snapshot(&id, &ip).await {
        if asked.elapsed() > SERVER_WAIT {
            bail!(
                "{HEALTH_NAME} didn't answer within {} s",
                SERVER_WAIT.as_secs()
            );
        }
        // Ended meanwhile: nobody waits five minutes for that.
        {
            let plat = k.platform.lock().await;
            may_run(&plat.store, &plat.data_dir, &plane.project_id)?;
        }
        tokio::time::sleep(SERVER_POLL).await;
    }
    Ok(())
}

/// The VM is down. In this order: on record, the marker, then what the marker is about. Returns the
/// room for a new disk, to be held until that is there.
async fn prepare(k: &Keeper, plane: &MailboxPlane, id: &str) -> Result<Option<Reserved>> {
    let (store, data_dir) = {
        let plat = k.platform.lock().await;
        (plat.store.clone(), plat.data_dir.clone())
    };
    let facts = k.about.facts(&store, plane)?;
    let recorded = store.record_mail_vm(plane)?;
    places::claim(&data_dir, &recorded.plane, recorded.first)?;
    places::check(&data_dir, &recorded.plane)?;
    // One that is there boots at the size it has if need be ([`super::disk_mib`]).
    let room = match places::disk_mib(&data_dir, &plane.project_id)? {
        Some(_) => None,
        None => {
            let mib = store.mail_disk_mib(&plane.project_id)?;
            Some(k.room.reserve(&data_dir, &plane.project_id, mib)?)
        }
    };
    let image = vm_paths::metadata_image(&data_dir, id);
    let layers = data_dir.join("baselayers");
    tokio::task::spawn_blocking(move || layer_plan::write_mail_image(&layers, &facts, &image))
        .await??;
    k.platform.lock().await.allocate_vm(id)?;
    Ok(room)
}
