//! A mailbox into the project's own bucket (docs/managed-mailboxes-design.md §8.5):
//! [`jkbase_mail_admin::export`] reads them out of the mail VM, and
//! [`HostUpload`](crate::objectstore_service::host_upload) puts the archive away.
//!
//! **The object is there only when the archive is whole.** The export's row is the one record of how
//! far it is, and every end goes through [`Exporter::settle`]: this job's, a panic's, and, at the next
//! start, that of a server that was killed. It ends the upload, and says `done` only if the object is
//! there with the size it was to have.
//!
//! **It holds nothing up.** Once the plane changes state, its VM goes or the mailbox closes, the job
//! is dropped where it stands, in the middle of a letter too. It holds the plane's turn only while
//! its password is made, and the bucket's write gate for one part at a time. Its password is no row's:
//! while it is noted in [`Notes`](super::reconcile), the reconciler leaves it alone, and after that
//! takes it for one that nobody lists, and removes it. In the VM it ends after an hour by itself.
//!
//! One at a time on the host, in the order they were asked for; so also the memory is one part's.

use super::deliver::Deliverer;
use super::reconcile::{Connect, Tcp, is_on, same};
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::host_upload::{HostUpload, MOST, Target, UploadError};
use anyhow::Result;
use bytes::Bytes;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_control::api::{ExportNotBegun, ExportRequest, MailExport};
use jkbase_control::auth::{generate_mailbox_id, timestamp};
use jkbase_control::mail::export_notice::export_notice;
use jkbase_control::mail::mailbox_deliver::{MailboxHost, Times, Tried};
use jkbase_control::store::{
    ExportState, Mailbox, MailboxExport, MailboxPlane, MailboxRefusal, NewExport, PlaneState,
};
use jkbase_mail_admin::export::{Counts, ExportError, Limits, Reader, Sink, export};
use jkbase_mail_admin::{Client, Dial, EXPORT_LIFE, add_export_password};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout};
use tracing::{error, info, warn};

/// Between two looks whether an export may go on.
const LOOK: Duration = Duration::from_secs(1);
const WAKE_MOST: Duration = Duration::from_secs(60);
/// For the plane's turn: a whole run of the reconciler, and some.
const TURN_MOST: Duration = Duration::from_secs(360);
/// For its mail server to listen after a cold start, and to make the password.
const PASSWORD_MOST: Duration = Duration::from_secs(60);
/// From before the password is made. Over before the password is.
const READ_MOST: Duration = EXPORT_LIFE.saturating_sub(Duration::from_secs(60));
/// With events and contacts: at most about 60 MB in memory.
const LETTERS_MOST: usize = 1_000_000;
/// For the store to end an upload. What it doesn't do then, its sweeper does within a day.
const SETTLE_MOST: Duration = Duration::from_secs(60);
/// Between two looks whether the object is there, while the store can't tell.
const SETTLE_AGAIN: Duration = Duration::from_secs(60);
const NOTICE_TRIES: u32 = 3;
const NOTICE_AGAIN: Duration = Duration::from_secs(30);
const NOTICE_MOST: Duration = Duration::from_secs(90);

pub(crate) struct Exporter<C = Tcp> {
    host: Arc<Deliverer<C>>,
    storage: Arc<ObjectStoreService>,
    slot: Semaphore,
}

/// Why there is no archive, in our words, for the customer.
type Why = String;

/// Where the archive goes.
struct Archive(HostUpload);

impl Sink for Archive {
    async fn put(&mut self, piece: Bytes) -> Result<()> {
        Ok(self.0.write(&piece).await?)
    }
}

impl<C: Connect> Exporter<C> {
    pub(crate) fn new(host: Arc<Deliverer<C>>, storage: Arc<ObjectStoreService>) -> Arc<Self> {
        Arc::new(Self {
            host,
            storage,
            slot: Semaphore::new(1),
        })
    }

    /// End what the server before this one left. Before any is begun: a mailbox whose row is still
    /// open gets no other.
    pub(crate) fn end_old(self: &Arc<Self>) {
        let old: Vec<MailboxExport> = match self.host.reconciler.store.unsettled_mailbox_exports() {
            Ok(old) => old,
            Err(e) => {
                let e = format!("{e:#}");
                return error!(error = %e, "exports of before the start can't be read");
            }
        };
        for row in old {
            let this = self.clone();
            tokio::spawn(async move {
                let row = match row.open() {
                    false => Some(row),
                    true => {
                        let why = "the server was restarted meanwhile; start it again";
                        this.settle(&row, Err(why.into())).await
                    }
                };
                this.tell(row).await;
            });
        }
    }

    async fn run(self: Arc<Self>, row: MailboxExport) {
        let made = {
            let slot = tokio::select! {
                slot = self.slot.acquire() => slot.map_err(|_| "the server is stopping".into()),
                why = self.unfit(&row, None) => Err(why),
            };
            match &slot {
                Err(why) => Err(String::clone(why)),
                Ok(_) => {
                    // Apart, so that a panic too is an end like any other.
                    let (this, of) = (self.clone(), row.clone());
                    let made = tokio::spawn(async move { this.make(&of).await }).await;
                    made.unwrap_or_else(|e| {
                        error!(project = %row.project_id, error = %e, "an export broke off");
                        Err("something went wrong on our side".into())
                    })
                }
            }
        };
        // Without the slot: it may wait for a store that doesn't answer.
        let done = self.settle(&row, made).await;
        self.tell(done).await;
    }

    /// What the export went by isn't so any more. `vm`: also the plane as it was, and its VM's start.
    async fn unfit(&self, row: &MailboxExport, vm: Option<(&MailboxPlane, Option<u64>)>) -> Why {
        loop {
            if let Err(why) = self.fit(row, vm).await {
                return why;
            }
            sleep(LOOK).await;
        }
    }

    async fn fit(
        &self,
        row: &MailboxExport,
        vm: Option<(&MailboxPlane, Option<u64>)>,
    ) -> Result<Mailbox, Why> {
        let at = &self.host.reconciler;
        let project = &row.project_id;
        let unread = |e: anyhow::Error| {
            let e = format!("{e:#}");
            warn!(%project, error = %e, "an export can't go on");
            "something went wrong on our side".to_string()
        };
        let plane = at.store.mailbox_plane(project).map_err(unread)?;
        let plane = plane.filter(|p| p.mbx_id == row.mbx_id && p.tenant_id == row.tenant_id);
        let plane = plane.ok_or("the project's mailboxes are gone")?;
        let changed = vm.is_some_and(|(was, _)| !same(was, &plane));
        if !is_on(&plane) || changed {
            return Err(match plane.state {
                PlaneState::Revoked => "the project's mail was stopped by an operator",
                PlaneState::Upgrading => "the project's mail server is being upgraded",
                _ => "the project's mail server was stopped",
            }
            .into());
        }
        if at.store.mail_vm_may_run(project).is_err() {
            return Err("the project's mail was stopped by an operator".into());
        }
        let rows = at.store.list_mailboxes(project).map_err(unread)?;
        let rows = rows.unwrap_or_default();
        let mailbox = rows.into_iter().find(|m| m.id == row.mailbox_id);
        let mailbox = mailbox.ok_or("the mailbox is gone")?;
        if let Err(why) = mailbox.can_be_exported() {
            return Err(match why {
                MailboxRefusal::Suspended => "the mailbox was suspended",
                MailboxRefusal::Deleted => "the mailbox was deleted",
                _ => "the mailbox can't be read now",
            }
            .into());
        }
        if let Some((plane, Some(start))) = vm {
            if at.marker(project).await != Some(start) {
                return Err("the project's mail server was restarted meanwhile".into());
            }
            // It isn't idle.
            self.host.stamp(plane).await;
        }
        Ok(mailbox)
    }

    /// Up to where the object is there whole; or why not.
    async fn make(&self, row: &MailboxExport) -> Result<(), Why> {
        let at = &self.host.reconciler;
        let project = &row.project_id;
        self.fit(row, None).await?;
        self.step(row, |r| r.state = ExportState::Running)?;
        let plane = at.store.mailbox_plane(project);
        let plane = plane.ok().flatten().filter(is_on);
        let plane = plane.ok_or("the project's mail server was stopped")?;

        self.host.stamp(&plane).await;
        let start = tokio::select! {
            up = timeout(WAKE_MOST, self.host.awake(&plane)) => up.map_err(|_| "too slow".into()),
            why = self.unfit(row, Some((&plane, None))) => return Err(why),
        };
        let start = start.and_then(|up| up).map_err(|e| {
            warn!(%project, error = %e, "no export: its mail VM isn't up");
            "the project's mail server didn't start; try again later"
        })?;
        // Not dropped halfway: `settle` has to find it.
        let to = target(row);
        let upload = HostUpload::begin(self.storage.clone(), to, "application/x-tar").await;
        let upload = upload.map_err(|e| said(project, e))?;
        let (counts, upload) = tokio::select! {
            read = self.read(row, &plane, start, upload) => match read {
                Ok(read) => read,
                // A change is seen at the door too, where it is an error like any other.
                Err(why) => {
                    let changed = self.fit(row, Some((&plane, Some(start)))).await.err();
                    return Err(changed.unwrap_or(why));
                }
            },
            why = self.unfit(row, Some((&plane, Some(start)))) => return Err(why),
        };

        self.fit(row, Some((&plane, Some(start)))).await?;
        let bytes = upload.bytes();
        self.step(row, |r| {
            r.letters = counts.letters;
            r.letter_bytes = counts.letter_bytes;
            (r.events, r.contacts) = (counts.events, counts.contacts);
            r.archive_bytes = bytes;
            r.completing = true;
        })?;
        upload.complete().await.map_err(|e| said(project, e))
    }

    /// All of the mailbox, into `upload`, which is no object yet. May be dropped at any point.
    async fn read(
        &self,
        row: &MailboxExport,
        plane: &MailboxPlane,
        start: u64,
        upload: HostUpload,
    ) -> Result<(Counts, HostUpload), Why> {
        let at = &self.host.reconciler;
        let project = &row.project_id;
        let (account, password, until) = {
            let turn = at.turns.of(&plane.mbx_id);
            let turn = timeout(TURN_MOST, turn.lock()).await;
            let _turn = turn.map_err(|_| "the project's mail server is busy; try again later")?;
            let mailbox = self.fit(row, Some((plane, Some(start)))).await?;
            let account = mailbox.vm_account_id.unwrap_or_default();
            let secret = at.store.mail_management_secret(project, &plane.mbx_id);
            let secret = secret.map_err(|e| ours(project, e))?;
            let began = Instant::now();
            let door = || {
                self.host
                    .door(plane, start, HTTP_PORT, began + PASSWORD_MOST)
            };
            // A cold start may take longer than a call.
            let dialed = timeout(PASSWORD_MOST, door().dial()).await;
            let dialed = dialed.map_err(anyhow::Error::from).and_then(|d| d);
            dialed.map_err(|e| {
                warn!(%project, error = %format!("{e:#}"), "no export: the mail VM doesn't answer");
                "the project's mail server doesn't answer; try again later"
            })?;
            let tag = generate_mailbox_id("export");
            // Before the VM has it, and in the turn: no run of the reconciler sees one without the
            // other.
            at.note_export(&row.mailbox_id, tag.clone());
            let client = Client::new(door(), secret.expose());
            let made = add_export_password(&client, &row.mailbox_id, &account, &tag).await;
            let password = made.map_err(|e| self.unread(row, e.into()))?;
            (account, password, began + READ_MOST)
        };
        let mut archive = Archive(upload);
        let door = self.host.door(plane, start, HTTP_PORT, until);
        let reader = Reader::new(door, &row.address, &account, &password);
        let limits = Limits {
            letters: LETTERS_MOST,
            bytes: MOST,
            time: until.saturating_duration_since(Instant::now()),
        };
        let counts = export(&reader, limits, &mut archive).await;
        let counts = counts.map_err(|e| self.unread(row, e))?;
        archive.0.flush().await.map_err(|e| said(project, e))?;
        Ok((counts, archive.0))
    }

    /// `e` for the customer. The operator gets more.
    fn unread(&self, row: &MailboxExport, e: ExportError) -> Why {
        let project = &row.project_id;
        let e = match e {
            ExportError::Sink(e) => match e.downcast::<UploadError>() {
                Ok(e) => return said(project, e),
                Err(e) => return ours(project, e),
            },
            e => e,
        };
        warn!(%project, mailbox = %row.mailbox_id, error = %e, "a mailbox can't be exported");
        match e {
            ExportError::Server(jkbase_mail_admin::Error::Refused(_)) => {
                "the project's mail server refused to give the mailbox out. Its version may be too \
                 old for that: ask the operator to upgrade it"
            }
            ExportError::Server(_) => {
                "the project's mail server broke off or gave an answer that makes no sense; try \
                 again later"
            }
            ExportError::Unsettled(_) => {
                "the mailbox changes too fast, or something in it can't be read; try again when \
                 less happens in it"
            }
            ExportError::TooMuch(_) => "the mailbox is larger than one archive can be",
            ExportError::TimeUp => "it took over an hour, and an export may not take longer",
            ExportError::Sink(_) => "something went wrong on our side",
        }
        .into()
    }

    /// `Err` if the row isn't this export's any more: then nobody would hear of its end.
    fn step(
        &self,
        row: &MailboxExport,
        step: impl FnOnce(&mut MailboxExport),
    ) -> Result<MailboxExport, Why> {
        let now = self.host.reconciler.store.step_mailbox_export(row, step);
        let now = now.map_err(|e| ours(&row.project_id, e))?;
        now.ok_or_else(|| "the mailbox is gone".into())
    }

    /// The export `row` is over: nothing is left of it but the object, if that is whole. The row as it
    /// is then.
    async fn settle(&self, row: &MailboxExport, made: Result<(), Why>) -> Option<MailboxExport> {
        let at = &self.host.reconciler;
        at.forget_export(&row.mbx_id, &row.mailbox_id);
        let project = &row.project_id;
        let made = match made {
            Ok(()) => Ok(()),
            // Its last step may have been taken all the same.
            Err(_) if self.whole(row).await => Ok(()),
            Err(why) => {
                let to = target(row);
                match timeout(SETTLE_MOST, self.storage.drop_uploads(&to)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warn!(%project, error = %e, "an export's upload stays for a day"),
                    Err(_) => warn!(%project, "an export's upload stays for a day"),
                }
                Err(why)
            }
        };
        match &made {
            Ok(()) => info!(%project, mailbox = %row.mailbox_id, "a mailbox was exported"),
            Err(why) => info!(%project, mailbox = %row.mailbox_id, %why, "an export failed"),
        }
        let ended = self.step(row, |r| {
            r.state = match made {
                Ok(()) => ExportState::Done,
                Err(_) => ExportState::Failed,
            };
            r.ended_unix = Some(timestamp());
            r.why = made.err();
        });
        ended.ok()
    }

    /// [`Self::is_whole`], once that can be told: until then the export isn't over, and its row says so.
    async fn whole(&self, row: &MailboxExport) -> bool {
        loop {
            match self.is_whole(row).await {
                Ok(whole) => return whole,
                Err(e) => {
                    warn!(project = %row.project_id, error = %format!("{e:#}"),
                        "nobody can tell yet whether an export's object is there")
                }
            }
            sleep(SETTLE_AGAIN).await;
        }
    }

    /// Whether the object is there as the export was about to make it.
    async fn is_whole(&self, row: &MailboxExport) -> Result<bool> {
        let store = &self.host.reconciler.store;
        let now = store.mailbox_export(&row.mbx_id, &row.mailbox_id)?;
        let Some(now) = now.filter(|r| r.id == row.id && r.completing) else {
            return Ok(false);
        };
        match timeout(SETTLE_MOST, self.storage.size_of(&target(row))).await? {
            Ok(size) => Ok(size == Some(now.archive_bytes)),
            // The project is gone, and all it had.
            Err(UploadError::Refused(_)) => Ok(false),
            Err(UploadError::Broken(e)) => Err(e),
        }
    }

    /// Say it to whoever reads the mailbox, and write down whether that went.
    async fn tell(&self, row: Option<MailboxExport>) {
        let Some(row) = row.filter(|r| r.state == ExportState::Done) else {
            return;
        };
        let mut told = false;
        for n in 0..NOTICE_TRIES {
            if n > 0 {
                sleep(NOTICE_AGAIN).await;
            }
            match self.notice(&row).await {
                Tried::Stored => told = true,
                Tried::NoVm(why) => {
                    info!(project = %row.project_id, %why, "the notice of an export waits");
                    continue;
                }
                _ => {}
            }
            break;
        }
        if !told {
            warn!(project = %row.project_id, mailbox = %row.mailbox_id,
                "a mailbox wasn't told of its export");
        }
        let _ = self.step(&row, |r| r.noticed = Some(told));
    }

    async fn notice(&self, row: &MailboxExport) -> Tried {
        let store = &self.host.reconciler.store;
        let plane = store.mailbox_plane(&row.project_id).ok().flatten();
        let plane = plane.filter(|p| p.mbx_id == row.mbx_id);
        let rows = store.list_mailboxes(&row.project_id).ok().flatten();
        let mut rows = rows.unwrap_or_default().into_iter();
        let mailbox = rows.find(|m| m.id == row.mailbox_id);
        let (Some(plane), Some(mailbox), Some(text)) = (plane, mailbox, export_notice(row)) else {
            return Tried::NotThisOne("there is nobody to tell".into());
        };
        let over_by = Instant::now() + NOTICE_MOST;
        let times = Times {
            send_by: over_by - NOTICE_MOST / 3,
            over_by,
        };
        let tried = self.host.notify(&plane, &mailbox, &text, times);
        let tried = timeout(NOTICE_MOST, tried).await;
        tried.unwrap_or_else(|_| Tried::NoVm("it took too long".into()))
    }
}

#[async_trait::async_trait]
impl<C: Connect> MailExport for Exporter<C> {
    async fn begin(self: Arc<Self>, what: ExportRequest) -> Result<MailboxExport, ExportNotBegun> {
        let id = generate_mailbox_id("export");
        let store = &self.host.reconciler.store;
        let now = timestamp();
        let to = Target {
            project_id: what.project_id,
            tenant_id: what.tenant_id,
            bucket: what.bucket,
            key: key(&what.address, &id, now),
        };
        match self.storage.has_bucket(&to).await {
            Ok(true) => {}
            Ok(false) => return Err(ExportNotBegun::NoBucket),
            // Deleted since it was looked up.
            Err(UploadError::Refused(_)) => {
                return Err(ExportNotBegun::Refused(MailboxRefusal::ProjectGone.into()));
            }
            Err(UploadError::Broken(e)) => return Err(ExportNotBegun::Failed(e)),
        }
        let new = NewExport {
            project_id: &to.project_id,
            tenant_id: &to.tenant_id,
            mailbox_id: &what.mailbox_id,
            id: &id,
            bucket: &to.bucket,
            key: &to.key,
        };
        let row = store.begin_mailbox_export(new, now);
        let row = row.map_err(ExportNotBegun::Failed)?;
        let row = row.map_err(ExportNotBegun::Refused)?;
        // Nothing to wait for between the row and this: whoever asked may be gone.
        tokio::spawn(self.clone().run(row.clone()));
        Ok(row)
    }
}

/// Nobody can guess it, and no other export has it.
fn key(address: &str, id: &str, now: u64) -> String {
    let at = i64::try_from(now).ok();
    let at = at.and_then(|t| chrono::DateTime::from_timestamp(t, 0));
    let at = at.map_or_else(String::new, |t| t.format("%Y%m%dT%H%M%SZ-").to_string());
    format!("mailbox-exports/{address}/{at}{id}.tar")
}

fn target(row: &MailboxExport) -> Target {
    Target {
        project_id: row.project_id.clone(),
        tenant_id: row.tenant_id.clone(),
        bucket: row.bucket.clone(),
        key: row.key.clone(),
    }
}

/// The bucket's words, if they are for the customer.
fn said(project: &str, e: UploadError) -> Why {
    match e {
        UploadError::Refused(why) => format!("the archive can't be stored: {why}"),
        UploadError::Broken(e) => ours(project, e),
    }
}

fn ours(project: &str, e: anyhow::Error) -> Why {
    warn!(%project, error = %format!("{e:#}"), "an export failed on our side");
    "something went wrong on our side; try again later".into()
}
