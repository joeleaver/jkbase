//! The steps after a mail disk was put back from its copy (docs/managed-mailboxes-design.md §7), and only
//! then its mail server opens (P0-MBX-RESTORE). [`super::restored`] says when, and keeps the VM down else.
//!
//! **In this order:** the VM starts with the newest layers and its queue held (the agent runs the
//! after-restore command before the server); accounts and app passwords are made what the store says, and
//! nothing is purged; what waits for outside is listed and cancelled, and what waits for our own mailboxes
//! gets new time, both twice, as the server itself queues letters meanwhile; then [`restored::finish`].
//! After that nothing is ever cancelled: people write again.
//!
//! **Each try begins at the first step.** A step looks at what is there and does what is missing, and what
//! must not be lost is on record before it is done: so a kill anywhere costs time only.
//!
//! **The guest is hostile.** What it says decides about its own plane alone. A try ends by [`STEPS_MOST`],
//! with its VM, and with its plane; it has one of the few places for a boot only while it boots.

use super::boot;
use super::deliver::{Patient, gone};
use super::keeper::{Hold, Keeper, blocked};
use super::pace::Try;
use super::reconcile::{Connect, Door, RUN_MOST, enter, incarnation, wanted};
use super::restore_mark::{self, Stands};
use super::restored;
use crate::platform::unix_now;
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_control::store::{
    CancelledLetter, Mailbox, MailboxPlane, ManagementSecret, PlaneState, QueueDrop, Store,
};
use jkbase_mail_admin::{
    Access, AllMailboxes, Client, OutsideLetter, Report, Wanted, cancel_outside, clear_parked,
    missing, reconcile, renew_inside,
};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::SemaphorePermit;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, error, info, warn};

/// All steps of one try once the VM is up. An honest queue of 100,000 letters may take an hour.
const STEPS_MOST: Duration = Duration::from_secs(3 * 3600);
/// More than [`clear_parked`] takes.
const CLEAR_MOST: Duration = Duration::from_secs(20 * 60);
/// Between two looks whether the plane is still the one whose steps these are.
const STILL_OURS: Duration = Duration::from_millis(500);
/// Failing for so long, it is the operator's to look at.
const ALARM_AFTER_SECS: u64 = 3600;

/// Where the steps are, as their tests see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reached {
    Up,
    RemadeListed,
    AccountsMade,
    AccountsNoted,
    Cancelled,
    Renewed,
    AllDone,
}

/// What the keeper asks of a VM for a restore. A test has another.
#[async_trait::async_trait]
pub(super) trait AfterRestore: Send + Sync {
    /// Bring the VM up from cold. `Ok` once its mail server answers.
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()>;
    /// Everything between that and [`restored::finish`].
    async fn carry_out(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()>;
    /// Of a plane that serves again. At least so many letters are left.
    async fn clear_parked(&self, k: &Keeper, plane: &MailboxPlane) -> Result<usize>;
    /// For a test to stop at.
    async fn reached(&self, _at: Reached) {}
}

/// By the VM of the project.
pub(super) struct ByVm<C>(pub(super) C);

#[async_trait::async_trait]
impl<C: Connect> AfterRestore for ByVm<C> {
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        boot::boot(k, plane).await
    }

    async fn carry_out(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        let up = Up::of(k, plane, &self.0).await?;
        up.within(STEPS_MOST, up.steps()).await
    }

    async fn clear_parked(&self, k: &Keeper, plane: &MailboxPlane) -> Result<usize> {
        let up = Up::of(k, plane, &self.0).await?;
        up.within(CLEAR_MOST, async {
            let door = up.door(PlaneState::On, CLEAR_MOST);
            let client = Client::new(door, up.secret()?.expose());
            Ok(clear_parked(&client).await?)
        })
        .await
    }
}

/// One start of a VM.
struct Up<'a, C> {
    k: &'a Keeper,
    store: Store,
    plane: &'a MailboxPlane,
    id: String,
    incarnation: u64,
    connect: &'a C,
}

impl<'a, C: Connect> Up<'a, C> {
    async fn of(k: &'a Keeper, plane: &'a MailboxPlane, connect: &'a C) -> Result<Self> {
        let id = vm_id(&plane.project_id, VmRole::Mail);
        let (store, incarnation) = {
            let plat = k.platform.lock().await;
            (plat.store.clone(), incarnation(&plat, &id))
        };
        Ok(Self {
            k,
            store,
            plane,
            id,
            incarnation: incarnation.context("its VM is down")?,
            connect,
        })
    }

    async fn within<T>(&self, most: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            did = timeout(most, work) => did.with_context(|| format!("it took over {most:?}"))?,
            () = gone(&self.k.platform, &self.id, self.incarnation) => bail!("its VM went away"),
        }
    }

    fn door(&self, while_it_is: PlaneState, most: Duration) -> Door<'_, C> {
        Door {
            platform: &self.k.platform,
            store: &self.store,
            plane: self.plane,
            while_it_is,
            incarnation: self.incarnation,
            until: Instant::now() + most,
            port: HTTP_PORT,
            connect: self.connect,
        }
    }

    fn secret(&self) -> Result<ManagementSecret> {
        let p = self.plane;
        self.store.mail_management_secret(&p.project_id, &p.mbx_id)
    }

    async fn reached(&self, at: Reached) {
        self.k.after_restore.reached(at).await;
    }

    async fn steps(&self) -> Result<()> {
        self.accounts().await?;
        for _ in 0..2 {
            self.queue().await?;
        }
        self.reached(Reached::AllDone).await;
        Ok(())
    }

    /// Nobody gets in by what the copy knows and the store doesn't.
    async fn accounts(&self) -> Result<()> {
        let now = unix_now();
        let rows = rows(&self.store, self.plane)?;
        // In a hold it says nowhere that a mailbox is to be purged.
        let wanted: Vec<Wanted> = rows.iter().map(|m| wanted(self.plane, m, now)).collect();
        // The server is up, but may not listen yet.
        let door = Patient(self.door(PlaneState::Starting, RUN_MOST));
        let client = Client::new(door, self.secret()?.expose());

        // On record before they are made: after a kill they'd look like any other.
        let lacks = missing(&client, &wanted).await;
        let lacks = lacks.context("which mailboxes the copy has")?;
        self.list_remade(&lacks)?;
        self.reached(Reached::RemadeListed).await;
        let mut report = reconcile(&client, &wanted, |_| None).await;
        self.list_remade(&report.remade)?;
        self.reached(Reached::AccountsMade).await;

        let shut = all_shut(&wanted, &mut report);
        let cut = || {
            self.k.sessions.cut_vm(&self.id);
        };
        // As far as it got, whatever is wrong with it.
        let noted = enter(&self.store, &self.plane.mbx_id, rows, report, now, cut);
        for what in &noted.says {
            warn!(project = %self.plane.project_id, "mail accounts of a restored disk: {what}");
        }
        shut?;
        ensure!(noted.written, "what its VM has can't be written down");
        self.reached(Reached::AccountsNoted).await;
        Ok(())
    }

    fn list_remade(&self, ids: &[String]) -> Result<()> {
        if !ids.is_empty() {
            let listed = self.store.list_remade_mailboxes(self.plane, ids)?;
            listed.context("its mailboxes were changed")?;
        }
        Ok(())
    }

    /// No letter of the copy goes out, and none for our own mailboxes is given up for its age.
    async fn queue(&self) -> Result<()> {
        // Now: a mailbox missing here has its mail cancelled.
        let ours = all_mailboxes(self.plane, &rows(&self.store, self.plane)?);
        let restore = self.plane.restore.as_ref().context("no restore")?;
        let client = Client::new(
            self.door(PlaneState::Starting, STEPS_MOST),
            self.secret()?.expose(),
        );
        // To nobody a letter is to stay for, all are outside.
        let stay = match &restore.queue_dropped {
            Some(_) => all_mailboxes(self.plane, &[]),
            None => ours.clone(),
        };
        let list = |letters: std::sync::Arc<Vec<OutsideLetter>>| {
            std::future::ready(self.list_cancelled(&letters))
        };
        let did = cancel_outside(&client, &stay, restore.restored_at, list).await;
        let did = did.context("the letters in its queue")?;
        self.reached(Reached::Cancelled).await;
        let renewed = renew_inside(&client, &ours, Utc::now()).await;
        let renewed = renewed.context("the letters for its mailboxes")?;
        info!(project = %self.plane.project_id, cancelled = did.letters, parked = did.parked, renewed,
            "a restored mail queue was gone through");
        self.reached(Reached::Renewed).await;
        Ok(())
    }

    /// `Err`, and none of them is cancelled, unless all are on record.
    fn list_cancelled(&self, letters: &[OutsideLetter]) -> Result<()> {
        let letters: Vec<_> = letters.iter().map(on_record).collect();
        let listed = self
            .store
            .list_cancelled_mail(self.plane, &letters, unix_now())?;
        listed.map(drop).context("its mailboxes were changed")
    }
}

fn on_record(l: &OutsideLetter) -> CancelledLetter {
    CancelledLetter {
        id: l.id.clone(),
        to: l.to.clone(),
        to_more: 0,
        from: Some(l.from.clone()),
        queued_unix: l.queued_at.and_then(|at| at.timestamp().try_into().ok()),
        cancelled_unix: None,
    }
}

/// Every row of `plane`, or an `Err` for one that can't be read.
fn rows(store: &Store, plane: &MailboxPlane) -> Result<Vec<Mailbox>> {
    let rows = store.list_mailboxes(&plane.project_id);
    let rows = rows.context("its mailboxes can't be read")?;
    rows.context("its mailboxes are gone")
}

fn all_mailboxes(plane: &MailboxPlane, rows: &[Mailbox]) -> AllMailboxes {
    let rows = rows.iter().map(|m| Ok(wanted(plane, m, 0)));
    let all: Result<_, Infallible> = AllMailboxes::of_rows(rows);
    match all {
        Ok(all) => all,
        Err(never) => match never {},
    }
}

/// Whether nobody can sign in but as the store says. What else the VM refused doesn't hold up a restore:
/// that is tried again while the plane serves.
fn all_shut(wanted: &[Wanted], report: &mut Report) -> Result<()> {
    if let Some(why) = report.broken.take() {
        return Err(why.context("its accounts"));
    }
    // A newer version's rows are nothing this one can judge.
    let known = wanted.iter().filter(|w| w.access != Access::Leave);
    let open = known.filter(|w| !report.shut.contains(&w.id)).count();
    ensure!(
        open == 0,
        "its VM doesn't take away who may no longer sign in to {open} mailboxes"
    );
    let n = report.strangers_in;
    ensure!(
        n == 0,
        "its VM doesn't keep {n} accounts of no known mailbox from signing in"
    );
    Ok(())
}

/// One try for `plane`, whose restore's steps are outstanding and whose VM is down, if it is time for one.
/// What went wrong is on the plane's row.
pub(super) async fn go(k: &Keeper, plane: &MailboxPlane) -> Result<()> {
    let (store, _) = k.store_and_dir().await;
    let project = &plane.project_id;
    tell(k, plane);
    if blocked(&store, project) || !k.pace(|p| p.may(&plane.mbx_id, Try::Boot)) {
        return Ok(());
    }
    let Ok(slot) = k.boots.try_acquire() else {
        return Ok(());
    };
    let plane = restored::starting(&store, restored::now(&store, plane)?)?;
    let went = tokio::select! {
        biased;
        went = one_try(k, &store, &plane, slot) => went,
        // The next round sees to what it is now, and to the VM.
        () = changed(&store, &plane) => {
            info!(%project, "the steps after a restore end: its mailboxes were changed");
            return Ok(());
        }
    };
    let Err(why) = went else {
        k.pace(|p| p.forget(&plane.mbx_id));
        return Ok(());
    };
    let why = format!("{why:#}");
    if let Err(e) = restored::down(k, project).await {
        warn!(%project, error = %format!("{e:#}"), "a mail VM whose steps failed isn't down yet");
    }
    if is_other(&store, &plane) {
        info!(%project, %why, "the steps after a restore end: its mailboxes were changed");
        return Ok(());
    }
    if blocked(&store, project) {
        info!(%project, %why, "the steps after a restore wait for the bandwidth cap");
        return Ok(());
    }
    warn!(%project, %why, "the steps after a restore aren't through; trying again later");
    k.pace(|p| p.tried(&plane.mbx_id, Try::Boot));
    store.note_restore_failure(&plane, &why, unix_now())?;
    Ok(())
}

async fn one_try(
    k: &Keeper,
    store: &Store,
    plane: &MailboxPlane,
    slot: SemaphorePermit<'_>,
) -> Result<()> {
    // Before a VM is started for nothing.
    rows(store, plane)?;
    let steps = restored::boot_for_steps(k, plane).await?;
    drop(slot);
    k.after_restore.reached(Reached::Up).await;
    k.after_restore.carry_out(k, plane).await?;
    restored::finish(k, plane, steps).await
}

/// Whether the plane isn't the one of `seen`, or its operator dropped the queue since. One that can't be
/// read is no answer.
fn is_other(store: &Store, seen: &MailboxPlane) -> bool {
    let of = |p: &MailboxPlane| {
        let r = p.restore.as_ref();
        let restore = r.map(|r| (r.restored_at, r.queue_dropped.is_some()));
        (p.mbx_id.clone(), p.state_seq, restore)
    };
    let now = store.mailbox_plane(&seen.project_id);
    now.is_ok_and(|now| now.as_ref().map(of) != Some(of(seen)))
}

/// Returns once [`is_other`].
async fn changed(store: &Store, seen: &MailboxPlane) {
    while !is_other(store, seen) {
        sleep(STILL_OURS).await;
    }
}

/// Once an hour. `error!` is what reaches the operator.
fn tell(k: &Keeper, plane: &MailboxPlane) {
    let project = &plane.project_id;
    let Some(r) = &plane.restore else { return };
    match &r.failure {
        Some(f) if unix_now().saturating_sub(f.first_unix) >= ALARM_AFTER_SECS => {
            if k.tell_hold(&plane.mbx_id, Hold::TooLong(r.restored_at)) {
                error!(%project, why = %f.why, times = f.times, since = f.first_unix,
                    "a restored mail disk doesn't get through its steps, and its mailboxes stay shut");
            }
        }
        _ => {
            if k.tell_hold(&plane.mbx_id, Hold::Lasts(r.restored_at)) {
                info!(%project, "a mail disk was restored: its mailboxes stay shut until its steps are done");
            }
        }
    }
}

/// Remove the letters the last restore of `project`'s disk parked, if that may have left any and its VM is
/// up anyway. Beside the keeper's steps: it ends with its plane as it was, and with its VM.
pub(super) async fn clear(k: &Keeper, project: &str) -> Result<()> {
    let (store, _) = k.store_and_dir().await;
    let Some(plane) = &store.mailbox_plane(project)? else {
        return Ok(());
    };
    let restore = plane.restore.as_ref();
    let due = plane.state == PlaneState::On && restore.is_some_and(|r| r.may_have_parked());
    if !due || !k.pace(|p| p.may(&plane.mbx_id, Try::Parked)) {
        return Ok(());
    }
    let id = vm_id(project, VmRole::Mail);
    if incarnation(&*k.platform.lock().await, &id).is_none() {
        return Ok(());
    }
    let left = tokio::select! {
        biased;
        left = k.after_restore.clear_parked(k, plane) => left,
        () = changed(&store, plane) => return Ok(()),
    };
    k.pace(|p| p.tried(&plane.mbx_id, Try::Parked));
    match left {
        Ok(0) => drop(store.mail_parked_cleared(plane, unix_now())?),
        Ok(n) => debug!(%project, n, "letters parked after a restore still wait for a mailbox"),
        Err(e) => {
            warn!(%project, error = %format!("{e:#}"), "letters parked after a restore can't be cleared yet")
        }
    }
    Ok(())
}

impl Keeper {
    /// [`Store::drop_restored_queue`], and a try soon: one under way ends, and none waits for its turn.
    /// `NotHeld` too if the disk says that it is through and the row doesn't know yet: nothing is
    /// cancelled any more.
    pub(super) async fn drop_restored_queue(
        &self,
        project: &str,
        restored_at: u64,
        by: &str,
    ) -> Result<QueueDrop> {
        let (store, data_dir) = self.store_and_dir().await;
        let _ends = self.restore_ends.lock().await;
        if let Some(plane) = store.mailbox_plane(project)?
            && plane.in_restore()
            && restore_mark::stands(&data_dir, &plane)? != Stands::Held
        {
            return Ok(QueueDrop::NotHeld);
        }
        let said = store.drop_restored_queue(project, restored_at, by, unix_now())?;
        if let QueueDrop::Asked(plane) = &said {
            warn!(%project, by, "the operator drops all letters in the queue of a restored mail disk");
            self.pace(|p| p.forget(&plane.mbx_id));
        }
        Ok(said)
    }
}

#[async_trait::async_trait]
impl jkbase_control::api::MailRestores for Keeper {
    async fn drop_queue(&self, project: &str, restored_at: u64, by: &str) -> Result<QueueDrop> {
        self.drop_restored_queue(project, restored_at, by).await
    }
}

#[cfg(test)]
#[path = "after_restore_tests.rs"]
mod tests;
