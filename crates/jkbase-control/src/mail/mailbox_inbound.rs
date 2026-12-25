//! The mailbox part of the edge's inbound calls ([`super::inbound`] has the routes): the store
//! decides, and nothing here hands a message to a mail VM yet, so an accepted copy stays with the
//! edge (docs/managed-mailboxes-design.md §5.4).

use super::inbound::{InboundEdge, blocking, retry};
use crate::store::{MailboxDelivery, MailboxRcpt};
use axum::Json;
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_inbound::*;
use std::sync::Arc;

/// `None`: the app's rule is asked, as it always is while mailboxes are off.
pub(super) fn rcpt(st: &InboundEdge, recipient: &str) -> anyhow::Result<Option<RcptResponse>> {
    if !st.mailboxes {
        return Ok(None);
    }
    st.store.mailbox_inbound_rcpt(recipient, (st.now)())
}

/// `None`: it is the app's to reserve. `Some(None)`: malformed.
pub(super) fn reserve(
    st: &InboundEdge,
    r: &InboundReserveRequest,
) -> anyhow::Result<Option<Option<InboundReserveResponse>>> {
    let defer = |reason| Ok(Some(Some(InboundReserveResponse::Defer { reason })));
    if r.recipients.iter().any(|a| a.mailbox.is_some()) {
        if !st.mailboxes {
            return defer(RcptDefer::MailboxUnavailable);
        }
        // The store refuses one that is for an app too.
        return st
            .store
            .reserve_mailbox_inbound(&r.in_id, &r.recipients, r.size, (st.now)())
            .map(Some);
    }
    if st.mailboxes {
        // One made since `RCPT`: its mail isn't the app's. The sender retries and gets it there.
        for a in &r.recipients {
            if st.store.mailbox_rcpt(&a.recipient)? != MailboxRcpt::NotAMailbox {
                return defer(RcptDefer::Unavailable);
            }
        }
    }
    Ok(None)
}

/// Never an answer that drops a copy the store doesn't call settled or purged.
pub(super) async fn deliver(st: &Arc<InboundEdge>, to: MailboxTarget, in_id: String) -> Response {
    let st = st.clone();
    let found = blocking("mailbox deliver", move || {
        st.store.mailbox_delivery(&to, &in_id)
    });
    match found.await {
        Ok(MailboxDelivery::Answer(a)) => Json(a).into_response(),
        Ok(MailboxDelivery::Ready(_)) => retry("mail servers take no deliveries yet"),
        Err(r) => r,
    }
}
