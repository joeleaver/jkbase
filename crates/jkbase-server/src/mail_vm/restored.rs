//! A mail VM whose disk was put back stays down until its restore is through (P0-MBX-RESTORE): the copy
//! holds letters that were sent long ago, and app passwords revoked since. FAILS CLOSED: nobody boots it
//! ([`super::restore_mark::may_boot`]) but who carries out the steps after a restore, with [`Steps`] in hand.
//!
//! That is [`super::after_restore`]: [`boot_for_steps`], the steps, then [`finish`]. If [`Steps`] is dropped
//! before that, or the server ends, the VM goes down again and all is done anew. No operator's command
//! skips them.

use super::keeper::{Hold, Keeper};
use super::restore_mark::{self, Stands, cant_read_now, may_boot};
use super::{after_restore, stop};
use crate::platform::{VmLifecycle, unix_now as now_unix};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, bail, ensure};
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, RestoreHold, Store};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{error, info};

/// Which restore's steps are being carried out, by project. In memory only: after a restart no VM that
/// was up for them is adopted.
#[derive(Clone, Default)]
pub(crate) struct AtSteps(Arc<Mutex<HashMap<String, u64>>>);

impl AtSteps {
    pub(crate) fn of(&self, project: &str) -> Option<u64> {
        self.0.lock().unwrap().get(project).copied()
    }

    /// As if the steps went on, until it is dropped.
    #[cfg(test)]
    pub(crate) fn hold(&self, project: &str) -> impl Drop + use<> {
        self.begin(project, 1).unwrap()
    }

    fn begin(&self, project: &str, restored_at: u64) -> Result<Steps> {
        let mut at = self.0.lock().unwrap();
        ensure!(
            !at.contains_key(project),
            "the steps after the restore of {project}'s mail disk are under way already"
        );
        at.insert(project.into(), restored_at);
        Ok(Steps {
            all: self.clone(),
            project: project.into(),
            restored_at,
        })
    }
}

/// While it lives, the mail VM of its project may be up for the steps after this one restore.
pub(super) struct Steps {
    all: AtSteps,
    project: String,
    restored_at: u64,
}

impl Drop for Steps {
    fn drop(&mut self) {
        self.all.0.lock().unwrap().remove(&self.project);
    }
}

/// Boot the VM of `plane`, whose restored disk is in place, for the steps. It isn't `on`: nobody gets in,
/// and nothing it submits is taken. After an `Err` it is down.
pub(super) async fn boot_for_steps(k: &Keeper, plane: &MailboxPlane) -> Result<Steps> {
    let (store, data_dir) = k.store_and_dir().await;
    let plane = now(&store, plane)?;
    let stands = restore_mark::stands(&data_dir, &plane)?;
    let at = plane.restore.as_ref().map(|r| r.restored_at);
    let (Stands::Held, Some(at)) = (&stands, at) else {
        bail!("no steps after a restore are to be carried out: {stands:?}");
    };
    let plane = starting(&store, plane)?;
    let all = k.platform.lock().await.mail_steps.clone();
    let steps = all.begin(&plane.project_id, at)?;
    k.after_restore.start(k, &plane).await?;
    Ok(steps)
}

/// All steps are done: the restore is through, and the plane `on`. Cut off after its first write it is
/// finished by the keeper ([`look`]); before that, the steps are done again.
pub(super) async fn finish(k: &Keeper, plane: &MailboxPlane, steps: Steps) -> Result<()> {
    let (store, data_dir) = k.store_and_dir().await;
    let _vm = stop::lock(&k.platform, &plane.project_id).await?;
    let _ends = k.restore_ends.lock().await;
    let dropped = |p: &MailboxPlane| {
        p.restore
            .as_ref()
            .is_some_and(|r| r.queue_dropped.is_some())
    };
    // The steps went by this: a drop asked for since isn't carried out yet.
    let as_dropped = dropped(plane);
    let plane = now(&store, plane)?;
    let held = plane.restore.as_ref().filter(|_| plane.in_restore());
    ensure!(
        plane.project_id == steps.project
            && held.is_some_and(|r| r.restored_at == steps.restored_at)
            && dropped(&plane) == as_dropped
            && plane.state == PlaneState::Starting,
        "the mailboxes of {} changed during the steps after their restore",
        plane.project_id
    );
    restore_mark::say_through(&data_dir, &plane, now_unix())?;
    end_row(&store, &data_dir, &plane)
}

/// `seen` as the store has it now.
pub(super) fn now(store: &Store, seen: &MailboxPlane) -> Result<MailboxPlane> {
    let plane = store.mailbox_plane(&seen.project_id)?;
    let plane = plane.filter(|p| p.mbx_id == seen.mbx_id);
    plane.with_context(|| format!("the mailboxes of {} are gone", seen.project_id))
}

pub(super) fn starting(store: &Store, plane: MailboxPlane) -> Result<MailboxPlane> {
    match plane.state {
        PlaneState::Starting => Ok(plane),
        PlaneState::Failed => store
            .step_mailbox_plane(&plane, PlaneStep::Starting)?
            .context("the mailboxes changed meanwhile"),
        s => bail!("the mailboxes of {} are {s:?}", plane.project_id),
    }
}

/// The disk says that its restore is through: the row, then the mark. The VM's lock is held.
fn end_row(store: &Store, data_dir: &Path, plane: &MailboxPlane) -> Result<()> {
    let plane = match restore_mark::stands(data_dir, plane)? {
        Stands::EndRow {
            restored_at,
            taken_unix,
        } => {
            let (project, id) = (&plane.project_id, &plane.mbx_id);
            match store.hold_restored_mail(project, id, restored_at, taken_unix, now_unix())? {
                RestoreHold::Through(p) => p,
                RestoreHold::Held(p) => store
                    .mail_restore_through(&starting(store, p)?, now_unix())?
                    .context("the mailboxes changed meanwhile")?,
            }
        }
        Stands::Unmark => plane.clone(),
        _ => return Ok(()),
    };
    restore_mark::unmark(data_dir, &plane, now_unix())?;
    info!(project = %plane.project_id, "the restore of the mail disk is through");
    Ok(())
}

/// Before anything else is done with `plane`, which is neither `off` nor revoked: whether a restore of its
/// disk keeps its VM down, which this then sees to: it says why, or does what is outstanding.
pub(super) async fn look(k: &Keeper, plane: &MailboxPlane) -> Result<bool> {
    let (store, data_dir) = k.store_and_dir().await;
    let project = &plane.project_id;
    let stands = match restore_mark::stands(&data_dir, plane) {
        Ok(Stands::No) => return Ok(false),
        Ok(s) => s,
        Err(e) if cant_read_now(&e) => return cant_tell(k, plane, &e).await,
        Err(e) => return refuse(k, &store, plane, &format!("{e:#}")).await,
    };
    match stands {
        Stands::No => {}
        Stands::EndRow { .. } | Stands::Unmark => {
            let _vm = stop::lock(&k.platform, project).await?;
            end_row(&store, &data_dir, &now(&store, plane)?)?;
        }
        Stands::CutShort => {
            let why = may_boot(&data_dir, plane, None).err();
            let why = why.context("the restore was finished meanwhile")?;
            if cant_read_now(&why) {
                return cant_tell(k, plane, &why).await;
            }
            return refuse(k, &store, plane, &format!("{why:#}")).await;
        }
        // The store is of another time than the disk.
        Stands::HoldAgain {
            restored_at,
            taken_unix,
        } => {
            down(k, project).await?;
            let _vm = stop::lock(&k.platform, project).await?;
            store.hold_restored_mail(
                project,
                &plane.mbx_id,
                restored_at,
                taken_unix,
                now_unix(),
            )?;
        }
        Stands::Held => {
            if k.platform.lock().await.mail_steps.of(project).is_some() {
                return Ok(true);
            }
            down(k, project).await?;
            after_restore::go(k, plane).await?;
        }
    }
    Ok(true)
}

/// What the files say can't be read just now: asked again at the next round. Until then nothing starts, for
/// a boot and a wake ask them too, and what serves goes on, unless the row alone keeps it down.
async fn cant_tell(k: &Keeper, plane: &MailboxPlane, why: &anyhow::Error) -> Result<bool> {
    let project = &plane.project_id;
    if plane.in_restore() && k.platform.lock().await.mail_steps.of(project).is_none() {
        down(k, project).await?;
    }
    if k.tell_hold(&plane.mbx_id, Hold::CantTell) {
        error!(%project, why = %format!("{why:#}"),
            "whether a restore keeps the mail VM down can't be read; it isn't started, nor stopped if it serves");
    }
    Ok(true)
}

/// Nothing here can help: `failed`, once, with the reason the operator reads.
async fn refuse(k: &Keeper, store: &Store, plane: &MailboxPlane, why: &str) -> Result<bool> {
    let project = &plane.project_id;
    down(k, project).await?;
    let told = plane
        .failure
        .as_deref()
        .is_some_and(|f| !f.is_empty() && why.starts_with(f));
    if plane.state != PlaneState::Failed || !told {
        error!(%project, why, "mail VM is kept down");
        // Failed for another reason, it must say this one.
        let plane = match plane.state {
            PlaneState::Failed => store.step_mailbox_plane(plane, PlaneStep::Starting)?,
            _ => Some(plane.clone()),
        };
        if let Some(plane) = plane {
            store.step_mailbox_plane(&plane, PlaneStep::Failed(why))?;
        }
    }
    Ok(true)
}

/// One that is up all the same, as whoever carried out the steps is gone.
pub(super) async fn down(k: &Keeper, project: &str) -> Result<()> {
    let id = vm_id(project, VmRole::Mail);
    let up = {
        let plat = k.platform.lock().await;
        !matches!(
            plat.vm_states.get(&id),
            None | Some(VmLifecycle::Hibernated)
        )
    };
    if up {
        k.sessions.cut_vm(&id);
        stop::stop(&k.platform, project).await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "restored_tests.rs"]
pub(super) mod tests;
