//! The mailbox part of the edge's inbound calls ([`super::inbound`] has the routes): the store
//! decides (docs/managed-mailboxes-design.md §5.2). Deliveries: [`super::mailbox_deliver`].

use super::inbound::InboundEdge;
use crate::store::MailboxRcpt;
use jkbase_common::mail_inbound::*;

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
