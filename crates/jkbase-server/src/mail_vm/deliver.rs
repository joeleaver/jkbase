//! One letter into one mailbox of a project's mail VM (docs/managed-mailboxes-design.md §5.4): wake
//! the VM, ask how much the mailbox holds, and hand the letter over if it fits.
//! [`jkbase_control::mail::mailbox_deliver`] calls it for one letter at a time of a mailbox, and
//! writes down how it went.
//!
//! **Whether there is room is decided here**: the mail program takes a letter for a full mailbox
//! with a `250` and lets it lie in its own queue, where nobody is told of it and it ends in time.
//!
//! **The letter goes to that VM alone** (P0-MBX-7), by the same [`Door`] as the host's secret. It is
//! open for longer than a call is, so the VM is watched, and the line cut once it is gone: what the
//! kernel still had to send would go to whoever gets the address next.
//!
//! A notice of the host's own goes the same way (`notify`).
//!
//! The guest is hostile: whatever waits for it here has an end, and no lock is held meanwhile. Nor is
//! the letter: it comes from the edge as fast as the VM takes it.

use super::reconcile::{Connect, Door, Reconciler, Tcp, incarnation, is_on};
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result};
use jkbase_common::mail_address::envelope_address;
use jkbase_common::mail_inbound::MailboxTarget;
use jkbase_common::mailbox::{HTTP_PORT, LMTP_PORT};
use jkbase_control::mail::mailbox_deliver::{MailboxHost, Message, Times, Tried};
use jkbase_control::store::{
    HeldWhy, Mailbox, MailboxDelivery, MailboxPlane, MailboxState, MailboxUse, PlaneState,
    ReadyCopy, Store,
};
use jkbase_mail_admin::{
    BrokenOff, Client, Delivery, Dial, Envelope, InUse, Letter, Pieces, Step, Unsendable,
    deliver_pieces, in_use,
};
use jkbase_proxy::ActivityTracker;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout_at};
use tracing::error;

/// What a letter grows by on its way in: the header with the address it was sent to, and those the
/// mail program puts before it.
const HEADERS: u64 = 4 << 10;
/// Between attempts at a VM whose mail server isn't listening yet.
const LISTENS_YET: Duration = Duration::from_millis(100);
/// Between two looks whether the VM a letter goes to is still there.
const STILL_THERE: Duration = Duration::from_millis(500);

pub(crate) struct Deliverer<C = Tcp> {
    pub(super) reconciler: Arc<Reconciler>,
    pub(super) activity: ActivityTracker,
    pub(super) connect: C,
}

/// For this letter, or its mailbox.
fn failed(why: impl std::fmt::Display) -> Tried {
    Tried::Held(HeldWhy::Failed, why.to_string())
}

/// For whatever letter it might have been.
fn no_vm(why: impl std::fmt::Display) -> Tried {
    Tried::NoVm(why.to_string())
}

struct FromEdge<'a>(&'a mut Message);

impl Pieces for FromEdge<'_> {
    async fn next(&mut self) -> Result<Option<bytes::Bytes>, BrokenOff> {
        self.0.next().await.map_err(|_| BrokenOff)
    }
}

/// Also when the mail server isn't listening yet, as after a cold start.
pub(super) struct Patient<'a, C>(pub(super) Door<'a, C>);

impl<C: Connect> Dial for Patient<'_, C> {
    type Stream = C::Stream;
    async fn dial(&self) -> Result<C::Stream> {
        loop {
            match self.0.dial().await {
                Err(e) if refused(&e) => sleep(LISTENS_YET).await,
                other => return other,
            }
        }
    }
}

fn refused(e: &anyhow::Error) -> bool {
    let io = e.downcast_ref::<std::io::Error>();
    io.is_some_and(|e| e.kind() == ErrorKind::ConnectionRefused)
}

impl Deliverer {
    pub(crate) fn new(reconciler: Arc<Reconciler>, activity: ActivityTracker) -> Arc<Self> {
        Arc::new(Self {
            reconciler,
            activity,
            connect: Tcp,
        })
    }
}

#[async_trait::async_trait]
impl<C: Connect> MailboxHost for Deliverer<C> {
    async fn deliver(&self, copy: &ReadyCopy, message: &mut Message, times: Times) -> Tried {
        // Before a VM is woken for it: no answer of its could make good on this.
        let envelope = match envelope(copy) {
            Ok(envelope) => envelope,
            Err(why) => return failed(unsendable(copy, why)),
        };
        let size = message.size();
        let vm = match timeout_at(times.send_by, self.ready(copy, size, times.send_by)).await {
            Ok(Ok(incarnation)) => incarnation,
            Ok(Err(tried)) => return tried,
            Err(_) => return no_vm("its VM isn't ready in time"),
        };
        self.stamp(&copy.plane).await;
        let tried = self.send(copy, &envelope, message, vm, times.over_by).await;
        self.stamp(&copy.plane).await;
        tried
    }

    async fn notify(
        &self,
        plane: &MailboxPlane,
        mailbox: &Mailbox,
        notice: &[u8],
        times: Times,
    ) -> Tried {
        let main = &mailbox.address;
        let letter = match Letter::new("", main, main, notice) {
            Ok(letter) => letter,
            Err(why) => return Tried::NotThisOne(why.to_string()),
        };
        let size = notice.len() as u64;
        let ready = self.ready_for_notice(plane, mailbox, size, times.send_by);
        let vm = match timeout_at(times.send_by, ready).await {
            Ok(Ok(incarnation)) => incarnation,
            Ok(Err(tried)) => return tried,
            Err(_) => return no_vm("its VM isn't ready in time"),
        };
        self.stamp(plane).await;
        let (envelope, mut message) = letter.parts();
        let by = times.over_by;
        let said = self.offer(plane, envelope, &mut message, vm, by).await;
        self.stamp(plane).await;
        self.tried(plane, said)
    }
}

fn unsendable(copy: &ReadyCopy, why: Unsendable) -> Unsendable {
    error!(in_id = %copy.copy.in_id, project = %copy.plane.project_id, %why,
        "accepted mail that can't be delivered; the edge keeps it");
    why
}

fn envelope(copy: &ReadyCopy) -> Result<Envelope, Unsendable> {
    let main = &copy.mailbox.address;
    // As the edge sent them, and one goes into a header. The same one each time: a letter that
    // comes twice is the same letter.
    let mut sent_to = copy.copy.recipients.iter();
    let sent_to = sent_to.find(|a| envelope_address(a).is_some());
    Envelope::new(&copy.copy.envelope_from, main, sent_to.unwrap_or(main))
}

impl<C: Connect> Deliverer<C> {
    /// So that the VM isn't put to sleep over it.
    pub(super) async fn stamp(&self, plane: &MailboxPlane) {
        let id = vm_id(&plane.project_id, VmRole::Mail);
        let now = std::time::Instant::now();
        self.activity.write().await.insert(id, now);
    }

    pub(super) fn door<'a>(
        &'a self,
        plane: &'a MailboxPlane,
        incarnation: u64,
        port: u16,
        until: Instant,
    ) -> Patient<'a, C> {
        Patient(Door {
            platform: &self.reconciler.platform,
            store: &self.reconciler.store,
            plane,
            while_it_is: PlaneState::On,
            incarnation,
            until,
            port,
            connect: &self.connect,
        })
    }

    /// The VM's start, once it runs; or why it doesn't.
    pub(super) async fn awake(&self, plane: &MailboxPlane) -> Result<u64, String> {
        let project = &plane.project_id;
        if self.reconciler.marker(project).await.is_none() {
            let wake = (self.reconciler.wake)(vm_id(project, VmRole::Mail));
            wake.await
                .map_err(|e| format!("its VM didn't wake: {e:?}"))?;
        }
        let up = self.reconciler.marker(project).await;
        up.ok_or_else(|| "its VM is down".into())
    }

    /// Wake the VM, and see that the mailbox is there: this start of the VM's, and what the mailbox
    /// holds. May wait for the VM for as long as it likes: the caller sets the limit.
    async fn holds(
        &self,
        plane: &MailboxPlane,
        mailbox: &Mailbox,
        by: Instant,
    ) -> Result<(u64, MailboxUse), Tried> {
        let project = &plane.project_id;
        if !is_on(plane) {
            return Err(no_vm("its mail server isn't on"));
        }
        self.stamp(plane).await;
        let incarnation = self.awake(plane).await.map_err(no_vm)?;
        let Some(account) = &mailbox.vm_account_id else {
            self.reconciler.ask(&plane.mbx_id);
            return Err(failed("it has no account yet"));
        };

        let store = &self.reconciler.store;
        let secret = store.mail_management_secret(project, &plane.mbx_id);
        let secret = secret.map_err(|e| no_vm(format_args!("{e:#}")))?;
        let door = || self.door(plane, incarnation, HTTP_PORT, by);
        // A cold start may take longer than a call.
        let listens = door().dial().await;
        listens.map_err(|e| no_vm(format_args!("{e:#}")))?;
        let client = Client::new(door(), secret.expose());
        let has = in_use(
            &client,
            &mailbox.id,
            account,
            &mailbox.address,
            &mailbox.aliases,
        );
        let (used_bytes, queued_bytes) = match has.await {
            Ok(InUse::Bytes { used, queued }) => (used, queued),
            Ok(InUse::Missing) => {
                self.reconciler.ask(&plane.mbx_id);
                return Err(Tried::Held(HeldWhy::Refused, "it has no account".into()));
            }
            Ok(InUse::Closed) => {
                self.reconciler.ask(&plane.mbx_id);
                return Err(failed("its account isn't open yet"));
            }
            Err(e) => return Err(no_vm(e)),
        };
        let said = MailboxUse {
            mailbox_id: mailbox.id.clone(),
            used_bytes,
            queued_bytes,
        };
        Ok((incarnation, said))
    }

    /// [`Self::holds`], and it has room for `size`: then it is the VM of this start that the letter
    /// is for.
    async fn ready(&self, copy: &ReadyCopy, size: u64, by: Instant) -> Result<u64, Tried> {
        let (plane, mailbox) = (&copy.plane, &copy.mailbox);
        let (incarnation, said) = self.holds(plane, mailbox, by).await?;
        // By the store's own numbers, with what else changed there while the VM woke.
        let target = MailboxTarget {
            mbx_id: plane.mbx_id.clone(),
            mailbox_id: mailbox.id.clone(),
        };
        let now = (self.reconciler.clock)();
        let (store, in_id) = (self.reconciler.store.clone(), copy.copy.in_id.clone());
        let again = tokio::task::spawn_blocking(move || noted(&store, &target, &in_id, said, now));
        let again = again.await.context("stopped").and_then(|again| again);
        match again.map_err(|e| no_vm(format_args!("{e:#}")))? {
            MailboxDelivery::Answer(answer) => Err(Tried::Answer(answer)),
            MailboxDelivery::Ready(now) if now.mailbox.state == MailboxState::Deleted => {
                Err(failed("the mailbox is deleted"))
            }
            MailboxDelivery::Ready(now) if size.saturating_add(HEADERS) > now.room => Err(
                Tried::Held(HeldWhy::NoRoom, "no room in the mailbox".into()),
            ),
            MailboxDelivery::Ready(_) => Ok(incarnation),
        }
    }

    /// As [`Self::ready`], for what isn't a copy of the edge's.
    async fn ready_for_notice(
        &self,
        plane: &MailboxPlane,
        mailbox: &Mailbox,
        size: u64,
        by: Instant,
    ) -> Result<u64, Tried> {
        let (incarnation, said) = self.holds(plane, mailbox, by).await?;
        let now = (self.reconciler.clock)();
        let (store, mbx_id) = (self.reconciler.store.clone(), plane.mbx_id.clone());
        let room = tokio::task::spawn_blocking(move || {
            let id = said.mailbox_id.clone();
            store.note_mailbox_use(&mbx_id, &[said], now)?;
            store.mailbox_room(&mbx_id, &id)
        });
        let room = room.await.context("stopped").and_then(|room| room);
        match room.map_err(|e| no_vm(format_args!("{e:#}")))? {
            None => Err(failed("the mailbox takes no mail")),
            Some(room) if size.saturating_add(HEADERS) > room => Err(Tried::Held(
                HeldWhy::NoRoom,
                "no room in the mailbox".into(),
            )),
            Some(_) => Ok(incarnation),
        }
    }

    /// The VM's answer to a letter; `None` if that VM went away over it.
    pub(super) async fn offer<P: Pieces>(
        &self,
        plane: &MailboxPlane,
        envelope: &Envelope,
        message: &mut P,
        incarnation: u64,
        by: Instant,
    ) -> Option<Delivery> {
        let door = self.door(plane, incarnation, LMTP_PORT, by);
        let within = by.saturating_duration_since(Instant::now());
        let id = vm_id(&plane.project_id, VmRole::Mail);
        tokio::select! {
            // An answer that came counts, whatever became of the VM since.
            biased;
            said = deliver_pieces(&door, envelope, message, within) => Some(said),
            () = gone(&self.reconciler.platform, &id, incarnation) => None,
        }
    }

    async fn send(
        &self,
        copy: &ReadyCopy,
        envelope: &Envelope,
        message: &mut Message,
        incarnation: u64,
        by: Instant,
    ) -> Tried {
        let plane = &copy.plane;
        let message = &mut FromEdge(message);
        let said = self.offer(plane, envelope, message, incarnation, by).await;
        if let Some(Delivery::Unsendable(why)) = said {
            unsendable(copy, why);
        }
        self.tried(plane, said)
    }

    /// What a VM's answer means; `None`: it went away.
    fn tried(&self, plane: &MailboxPlane, said: Option<Delivery>) -> Tried {
        // It may be this very letter that ended the VM.
        let Some(said) = said else {
            return failed("its VM went away");
        };
        match said {
            Delivery::Stored => Tried::Stored,
            Delivery::Refused {
                at: Step::Mailbox,
                code,
            } => {
                self.reconciler.ask(&plane.mbx_id);
                let why = format!("refused with {code} at {:?}", Step::Mailbox);
                Tried::Held(HeldWhy::Refused, why)
            }
            Delivery::Refused { at, code } | Delivery::Later { at, code } => {
                not_stored(at, format!("answered {code} at {at:?}"))
            }
            Delivery::Silent { at, why } => not_stored(at, format!("at {at:?}: {why}")),
            Delivery::BrokenOff => failed("the message broke off"),
            Delivery::Unsendable(why) => Tried::NotThisOne(why.to_string()),
        }
    }
}

fn not_stored(at: Step, why: String) -> Tried {
    match at {
        // It only gets there once it has taken the mailbox.
        Step::Message | Step::Answer => Tried::NotThisOne(why),
        // It has heard nothing of the letter yet.
        Step::Connect | Step::Hello => no_vm(why),
        // A sender is a stranger's to choose, and must not speak for the VM.
        Step::Sender | Step::Mailbox => failed(why),
    }
}

fn noted(
    store: &Store,
    target: &MailboxTarget,
    in_id: &str,
    said: MailboxUse,
    now: u64,
) -> Result<MailboxDelivery> {
    store.note_mailbox_use(&target.mbx_id, &[said], now)?;
    store.mailbox_delivery(target, in_id)
}

/// Returns once the VM `id` isn't the one of this start any more.
pub(super) async fn gone(platform: &Mutex<PlatformState>, id: &str, was: u64) {
    loop {
        sleep(STILL_THERE).await;
        if incarnation(&*platform.lock().await, id) != Some(was) {
            return;
        }
    }
}
