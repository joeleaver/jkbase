//! Mail for a mailbox names our letters by the ids that the provider gave them; its owner's mail
//! program knows only its own (docs/managed-mailboxes-design.md §6.4). So they are put back, for each
//! copy as it is offered: one spooled message may be for several projects, and the pairs are each
//! project's own.
//!
//! The spool file stays as it was received. What is sent then has another length and hash, and the
//! server is told those; but only of a file that still has the bytes it was spooled with. Of any
//! other, and after any trouble at all, the copy goes as it would have without this, so a damaged
//! file is found out the same way as ever.

use jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES;
use jkbase_common::mail_letter_ids::{LetterIdsFor, LetterIdsRequest};

use super::body::Found;
use super::dispatch::MailboxDispatcher;
use super::spool::{MailboxCopy, MailboxEnvelope};
use super::upload::Spooled;
use crate::letter_ids::{Named, answer, provider_part};

impl MailboxDispatcher {
    /// The message with its owner's ids, and its new hash; `None`: it goes as it is.
    pub(super) async fn with_own_ids(
        &self,
        env: &MailboxEnvelope,
        c: &MailboxCopy,
    ) -> Option<(Spooled, String)> {
        match self.own_ids(env, c).await {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!(in_id = %env.in_id, error = %e,
                    "inbound: a message's ids couldn't be replaced; it goes as it is");
                None
            }
        }
    }

    async fn own_ids(
        &self,
        env: &MailboxEnvelope,
        c: &MailboxCopy,
    ) -> std::io::Result<Option<(Spooled, String)>> {
        // A second look at the file, so that the first is untouched if nothing comes of this.
        let found = self.inner.spool.open_body(&env.in_id, env.size, None);
        let Found::Whole(mut message) = found.await? else {
            return Ok(None);
        };
        let Some(head) = message.head().await? else {
            return Ok(None);
        };
        let named = Named::find(&head, provider_part);
        if named.ids.is_empty() {
            return Ok(None);
        }
        let req = LetterIdsRequest {
            of: LetterIdsFor::Mailbox(c.mailbox.clone()),
            ids: named.ids.clone(),
        };
        let ids = answer(&env.in_id, self.inner.policy.letter_ids(&req)).await;
        let Some(new) = named.replaced(&head, |id| ids.get(id).cloned()) else {
            return Ok(None);
        };
        if env.size - head.len() as u64 + new.len() as u64 > MAX_INBOUND_MESSAGE_BYTES {
            return Ok(None);
        }
        message.with_head(head.len(), new, &env.sha256).await
    }
}

#[cfg(test)]
#[path = "letter_ids_tests.rs"]
mod tests;
