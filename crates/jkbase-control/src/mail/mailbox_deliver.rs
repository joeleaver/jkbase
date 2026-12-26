//! A mailbox's copy, from the edge into its mail VM (docs/managed-mailboxes-design.md §5.4): the
//! store decides, [`MailboxHost`] tries, and how that went is written down before the edge hears it.
//!
//! **The edge drops the copy on `Delivered`, `Deleted`, `Purged` and, if it lost the message, `Lost`
//! alone**, and those are only said
//! by the store. If the server stops between the VM's `250` and the record of it, the edge hands the
//! same bytes over again: the letter arrives twice, never not at all (P0-MAIL-3).
//!
//! **A VM may use all the time it is given**, so what is held meanwhile is its own: a place
//! ([`super::mailbox_places`]), none of them an app's, and no more of the message than a piece
//! ([`Message`]). Memory is nothing that one project could take from another.
//!
//! **Whose trouble it was** goes back with the answer: a VM that is waking, down or busy is asked
//! again soon, and only what is known against the letter itself makes it wait longer each time.

use super::deliver_body::Rest;
pub use super::deliver_body::{Broken, Message};
use super::inbound::{InboundEdge, blocking, retry, retry_soon};
use crate::store::{
    HeldWhy, InboundSettle, Mailbox, MailboxCopyEnd, MailboxCopyState, MailboxDelivery,
    MailboxPlane, MailboxState, ReadyCopy,
};
use axum::Json;
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_inbound::{DeliverMeta, DeliverResponse, MailboxTarget};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout};

/// The edge waits 90 s from before it connects (`DELIVER_TIMEOUT` in jkbase-mail) and then tries
/// again. Within this a letter is the VM's or it isn't, which leaves time to write that down.
pub(crate) const OVER_AFTER: Duration = Duration::from_secs(75);
/// A letter not begun by now isn't begun: the VM gets the rest for the letter alone.
pub(crate) const SEND_WITHIN: Duration = Duration::from_secs(40);
/// For a place. Without one the edge tries again later, and no try has failed.
pub(super) const PLACE_WAIT: Duration = Duration::from_secs(5);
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
    /// It hasn't, and the letter had no part in that: the VM is waking, down, or no mail server.
    NoVm(String),
    /// It hasn't, but took the mailbox at `RCPT`: so it knows it, whatever is wrong with this letter.
    NotThisOne(String),
    /// The store has changed its mind: this is what it says now.
    Answer(DeliverResponse),
}

/// The host side: a project's mail VM. `jkbase-server` implements it.
#[async_trait::async_trait]
pub trait MailboxHost: Send + Sync {
    /// Offer the letter to the VM, once, if it fits. Called for one letter at a time of a mailbox.
    /// [`Tried::Stored`] only after `message` said that it was whole. If that breaks off, what is
    /// answered here doesn't matter.
    async fn deliver(&self, copy: &ReadyCopy, message: &mut Message, times: Times) -> Tried;

    /// The same for a `notice` of the host's own ([`super::letter_notices`]): a whole message, for
    /// `mailbox` and nobody else, and nobody is its sender. Never [`Tried::Answer`].
    async fn notify(
        &self,
        plane: &MailboxPlane,
        mailbox: &Mailbox,
        notice: &[u8],
        times: Times,
    ) -> Tried;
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

/// As [`decide`], for an edge that has the message: a copy on record as lost is found again.
async fn decide_with_message(
    st: &Arc<InboundEdge>,
    to: &MailboxTarget,
    in_id: &str,
) -> Result<Box<ReadyCopy>, Response> {
    let (store, t, id) = (st.store.clone(), to.clone(), in_id.to_string());
    let found = blocking("mailbox found", move || {
        let lost = store
            .mailbox_copy(&t, &id)?
            .is_some_and(|c| matches!(c.state, MailboxCopyState::Lost { .. }));
        Ok(lost && store.found_mailbox_copy(&t, &id)?)
    });
    if found.await? {
        tracing::warn!(%in_id, mailbox = %to.mailbox_id, "the message of a lost copy is back");
    }
    decide(st, to, in_id).await
}

/// The edge has no message to hand over any more.
async fn lost(st: &Arc<InboundEdge>, to: MailboxTarget, in_id: String) -> Response {
    let (store, id, t, now) = (st.store.clone(), in_id.clone(), to.clone(), (st.now)());
    let answer = blocking("mailbox lost", move || {
        store.lose_mailbox_copy(&t, &id, now)
    });
    match answer.await {
        Ok(answer) => {
            if answer == DeliverResponse::Lost {
                tracing::error!(%in_id, mbx = %to.mbx_id, mailbox = %to.mailbox_id,
                    "accepted mail was lost: the edge doesn't have it any more");
            }
            Json(answer).into_response()
        }
        Err(answer) => answer,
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
    if !meta.body_lost
        && let Err(answer) = decide_with_message(st, &to, &meta.in_id).await
    {
        return message.unread(answer).await;
    }
    if meta.body_lost {
        return message.unread(lost(st, to, meta.in_id).await).await;
    }
    let Some(host) = st.mailbox_host.clone().filter(|_| st.mailboxes) else {
        let answer = retry("mail servers take no deliveries yet");
        return message.unread(answer).await;
    };
    // At once, before and after the wait: it was slow just now, and the edge has others to serve.
    let place = match st.places.rests(&to.mbx_id) {
        true => None,
        false => timeout(PLACE_WAIT, st.places.take(&to)).await.ok(),
    };
    let Some(place) = place.flatten().filter(|_| !st.places.rests(&to.mbx_id)) else {
        return message.unread(retry_soon("busy")).await;
    };
    let times = Times {
        send_by: begun + SEND_WITHIN,
        over_by: begun + OVER_AFTER,
    };
    let mut message = message.message(&meta.body_sha256);
    // Its own task: if the edge hangs up now, what the VM has is still written down, and the edge's
    // next try waits for the place until it is.
    let st = st.clone();
    let tried = tokio::spawn(async move {
        let ended = attempt(&st, &*host, &to, &meta.in_id, &mut message, times).await;
        drop(place);
        match ended {
            Ok(answer) => message.unread(answer).await,
            Err(answer) => message.checked(answer).await,
        }
    });
    tried.await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a delivery to a mailbox ended early");
        retry("the delivery ended early")
    })
}

/// `Err`: the VM was asked, and the copy stays.
async fn attempt(
    st: &Arc<InboundEdge>,
    host: &dyn MailboxHost,
    to: &MailboxTarget,
    in_id: &str,
    message: &mut Message,
    times: Times,
) -> Result<Response, Response> {
    // Again: whoever had the place before may have delivered this very copy.
    let copy = match decide(st, to, in_id).await {
        Ok(copy) => copy,
        Err(answer) => return Ok(answer),
    };
    let began = Instant::now();
    let tried = host.deliver(&copy, message, times).await;
    if let Some(answer) = message.broken() {
        // No try of the VM's: it was never told that the letter was over.
        return Err(answer);
    }
    let stored = matches!(tried, Tried::Stored);
    st.places.took(&to.mbx_id, began.elapsed(), stored);
    let project = &copy.plane.project_id;
    let (store, t, id, now) = (st.store.clone(), to.clone(), in_id.to_string(), (st.now)());
    let (tried, knows, soon) = match tried {
        Tried::NotThisOne(reason) => (Tried::Held(HeldWhy::Failed, reason), true, false),
        Tried::NoVm(reason) => (Tried::Held(HeldWhy::Failed, reason), false, true),
        tried => (tried, false, false),
    };
    let (known, answer) = match tried {
        Tried::NotThisOne(_) | Tried::NoVm(_) => unreachable!("made a `Held` above"),
        Tried::Answer(a) => return Ok(Json(a).into_response()),
        Tried::Stored => {
            let settled = blocking("mailbox settle", move || {
                store.settle_mailbox_copy(&t, &id, MailboxCopyEnd::Delivered, now)
            });
            match settled.await {
                Ok(end) => (
                    end != InboundSettle::Unknown,
                    Ok(Json(DeliverResponse::Delivered).into_response()),
                ),
                Err(answer) => return Err(answer),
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
                store.hold_mailbox_copy(&t, &id, why, knows, now)
            });
            match held.await {
                Ok(known) if soon => (known, Err(retry_soon(&reason))),
                Ok(known) => (known, Err(retry(&reason))),
                Err(answer) => return Err(answer),
            }
        }
    };
    if known {
        return answer;
    }
    // Purged or settled while the VM was at it: the store knows which.
    let now = decide(st, to, in_id).await;
    match now {
        Err(answer) => Ok(answer),
        Ok(_) => Err(retry("the copy has changed")),
    }
}
