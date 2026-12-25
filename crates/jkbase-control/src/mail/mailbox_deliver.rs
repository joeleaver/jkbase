//! A mailbox's copy, from the edge into its mail VM (docs/managed-mailboxes-design.md §5.4): the
//! store decides, [`MailboxHost`] tries, and how that went is written down before the edge hears it.
//!
//! **The edge drops the copy on `Delivered`, `Deleted` and `Purged` alone**, and those are only said
//! by the store. If the server stops between the VM's `250` and the record of it, the edge hands the
//! same bytes over again: the letter arrives twice, never not at all (P0-MAIL-3).
//!
//! **A VM may use all the time it is given**, so what is held meanwhile is its own: one place of its
//! mailbox, one of the few of its VM, and one of [`ALL_AT_ONCE`], none of them an app's.

use super::deliver_body::{BODY_READ, Rest};
use super::inbound::{InboundEdge, blocking, retry};
use crate::store::{
    HeldWhy, InboundSettle, MailboxCopyEnd, MailboxDelivery, MailboxState, ReadyCopy,
};
use axum::Json;
use axum::body::Bytes;
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_inbound::{DeliverMeta, DeliverResponse, MailboxTarget};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout};

/// The edge waits 90 s from before it connects (`DELIVER_TIMEOUT` in jkbase-mail) and then tries
/// again. Within this a letter is the VM's or it isn't, which leaves time to write that down.
pub(crate) const OVER_AFTER: Duration = Duration::from_secs(75);
/// A letter not begun by now isn't begun: the VM gets the rest for the letter alone.
pub(crate) const SEND_WITHIN: Duration = Duration::from_secs(40);
/// For a place. Without one the edge tries again later, and no try has failed.
const PLACE_WAIT: Duration = Duration::from_secs(5);
/// Each has a message of up to 25 MiB in memory.
pub(crate) const ALL_AT_ONCE: usize = 12;
/// Of one VM: it can keep these busy as long as it likes, and the others are everybody else's.
pub(crate) const PER_VM: usize = 3;

/// How far a try may go. The host keeps to it whatever the VM does.
#[derive(Debug, Clone, Copy)]
pub struct Times {
    /// Nothing of the letter is sent if it hasn't begun by then.
    pub send_by: Instant,
    pub over_by: Instant,
}

/// How a try went.
#[derive(Debug)]
pub enum Tried {
    /// The VM has the letter, on its disk.
    Stored,
    /// It hasn't, or it isn't known. The reason is for the log and the edge: nothing of the VM's own
    /// words.
    Held(HeldWhy, String),
    /// The store has changed its mind: this is what it says now.
    Answer(DeliverResponse),
}

/// The host side: a project's mail VM. `jkbase-server` implements it.
#[async_trait::async_trait]
pub trait MailboxHost: Send + Sync {
    /// Offer the letter to the VM, once, if it fits. Called for one letter at a time of a mailbox.
    async fn deliver(&self, copy: &ReadyCopy, message: &[u8], times: Times) -> Tried;
}

/// Who may have a letter on its way now.
pub(super) struct Places {
    all: Arc<Semaphore>,
    /// By `mbx_id`, and by that and the mailbox's id.
    of: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// One's places, until it is dropped.
struct Place(#[allow(dead_code)] [OwnedSemaphorePermit; 3]);

impl Default for Places {
    fn default() -> Self {
        Self {
            all: Arc::new(Semaphore::new(ALL_AT_ONCE)),
            of: Mutex::default(),
        }
    }
}

impl Places {
    fn of(&self, whose: String, most: usize) -> Arc<Semaphore> {
        let mut of = self.of.lock().unwrap();
        // One that nobody holds or waits for is no different from a new one.
        of.retain(|_, s| Arc::strong_count(s) > 1);
        let new = || Arc::new(Semaphore::new(most));
        of.entry(whose).or_insert_with(new).clone()
    }

    /// The mailbox's own first, the shared one last: who waits holds up nobody but those behind it.
    async fn take(&self, t: &MailboxTarget) -> Option<Place> {
        let mailbox = self.of(format!("{}|{}", t.mbx_id, t.mailbox_id), 1);
        let mailbox = mailbox.acquire_owned().await.ok()?;
        let vm = self.of(t.mbx_id.clone(), PER_VM);
        let vm = vm.acquire_owned().await.ok()?;
        let any = self.all.clone().acquire_owned().await.ok()?;
        Some(Place([mailbox, vm, any]))
    }
}

/// What the store says of the copy now: it to be delivered, or the answer.
async fn decide(
    st: &Arc<InboundEdge>,
    to: &MailboxTarget,
    in_id: &str,
) -> Result<Box<ReadyCopy>, Response> {
    let (store, t, id) = (st.store.clone(), to.clone(), in_id.to_string());
    let found = blocking("mailbox deliver", move || store.mailbox_delivery(&t, &id));
    match found.await? {
        MailboxDelivery::Answer(a) => Err(Json(a).into_response()),
        // Its account takes no mail. `undelete` opens it again, and the purge ends the copy too.
        MailboxDelivery::Ready(r) if r.mailbox.state == MailboxState::Deleted => {
            Err(retry("the mailbox is deleted"))
        }
        MailboxDelivery::Ready(r) => Ok(r),
    }
}

/// Never an answer that drops a copy the store doesn't call settled or purged.
pub(super) async fn deliver(
    st: &Arc<InboundEdge>,
    to: MailboxTarget,
    meta: DeliverMeta,
    message: Rest,
    begun: Instant,
) -> Response {
    // Before it takes a place: from here on the ids are the store's own.
    if let Err(answer) = decide(st, &to, &meta.in_id).await {
        return message.unread(answer).await;
    }
    let Some(host) = st.mailbox_host.clone().filter(|_| st.mailboxes) else {
        let answer = retry("mail servers take no deliveries yet");
        return message.unread(answer).await;
    };
    let Ok(Some(place)) = timeout(PLACE_WAIT, st.places.take(&to)).await else {
        return message.unread(retry("busy")).await;
    };
    let times = Times {
        send_by: begun + SEND_WITHIN,
        over_by: begun + OVER_AFTER,
    };
    let within = times.send_by.saturating_duration_since(Instant::now());
    let message = match message.read(&meta.body_sha256, within.min(BODY_READ)).await {
        Ok(message) => message,
        Err(answer) => return answer,
    };
    // Its own task: if the edge hangs up now, what the VM has is still written down, and the edge's
    // next try waits for the place until it is.
    let st = st.clone();
    let tried = tokio::spawn(async move {
        let _place = place;
        attempt(&st, &*host, &to, &meta.in_id, message, times).await
    });
    tried.await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a delivery to a mailbox ended early");
        retry("the delivery ended early")
    })
}

async fn attempt(
    st: &Arc<InboundEdge>,
    host: &dyn MailboxHost,
    to: &MailboxTarget,
    in_id: &str,
    message: Bytes,
    times: Times,
) -> Response {
    // Again: whoever had the place before may have delivered this very copy.
    let copy = match decide(st, to, in_id).await {
        Ok(copy) => copy,
        Err(answer) => return answer,
    };
    let tried = host.deliver(&copy, &message, times).await;
    drop(message);
    let project = &copy.plane.project_id;
    let (store, t, id, now) = (st.store.clone(), to.clone(), in_id.to_string(), (st.now)());
    let (known, answer) = match tried {
        Tried::Answer(a) => return Json(a).into_response(),
        Tried::Stored => {
            let settled = blocking("mailbox settle", move || {
                store.settle_mailbox_copy(&t, &id, MailboxCopyEnd::Delivered, now)
            });
            match settled.await {
                Ok(end) => (
                    end != InboundSettle::Unknown,
                    Json(DeliverResponse::Delivered).into_response(),
                ),
                Err(answer) => return answer,
            }
        }
        Tried::Held(why, reason) => {
            match why {
                HeldWhy::Refused => tracing::error!(%in_id, %project, mailbox = %to.mailbox_id,
                    %reason, "a mail VM doesn't know a mailbox of the store's; it takes no more mail"),
                _ => tracing::info!(%in_id, %project, mailbox = %to.mailbox_id, ?why, %reason,
                    "mail for a mailbox waits"),
            }
            let held = blocking("mailbox hold", move || {
                store.hold_mailbox_copy(&t, &id, why, now)
            });
            match held.await {
                Ok(known) => (known, retry(&reason)),
                Err(answer) => return answer,
            }
        }
    };
    if known {
        return answer;
    }
    // Purged or settled while the VM was at it: the store knows which.
    let now = decide(st, to, in_id).await;
    now.err().unwrap_or_else(|| retry("the copy has changed"))
}
