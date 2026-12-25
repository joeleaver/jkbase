//! Whether a spooled message is still what was spooled, and when it is given up.
//!
//! **A copy is offered as lost** once its body's file
//! - has been missing for [`LOST_AFTER`] and still is, in a spool that is otherwise there. A disk that
//!   isn't mounted, or can't be read, comes back;
//! - or was there for as long and [`DAMAGED_TRIES`] looks at it, and each found another length or other
//!   bytes. The server takes such a one from nobody, so it would wait for ever.
//!
//! A file that **can't be read** counts as neither: that is the disk's trouble, and it may pass. If the
//! right file is there again, at any time before, the copy goes as any other.

use std::io::{ErrorKind, Read as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::dispatch::MailboxDispatcher;
use super::spool::{MailboxCopy, MailboxEnvelope};
use super::upload::Spooled;
use crate::inbound::dispatch::backoff;
use crate::inbound::spool::InboundSpoolError;
use crate::now_unix;

/// How long after it was first found so a body that is missing or damaged still is taken for lost.
pub(super) const LOST_AFTER: u64 = 3600;
/// Two looks sooner after each other are one.
const APART: u64 = 60;
/// So many looks at a damaged one at least, whatever the clock did.
pub(super) const DAMAGED_TRIES: u32 = 6;

/// A body that isn't what was spooled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Damage {
    pub since: u64,
    /// Looks that found it so, all since then.
    pub tries: u32,
    /// The last that counted. The copies of one message share its file, and may look all at once.
    pub last: u64,
}

/// What there is of a body.
pub(super) enum Found {
    Whole(Spooled),
    Gone,
    Damaged(String),
}

/// What there is of a copy's message.
pub(super) enum Message {
    Whole(Spooled),
    Lost,
    /// Not to be had, but not known to be lost: look again then.
    NotNow(u64),
}

/// Whether the file has the bytes that `sha256` names.
pub(super) async fn has_bytes(path: &Path, sha256: &str) -> std::io::Result<bool> {
    let (path, sha256) = (path.to_path_buf(), sha256.to_string());
    let read = move || {
        let mut file = std::fs::File::open(path)?;
        let (mut hash, mut buf) = (Sha256::new(), vec![0; 64 << 10]);
        loop {
            match file.read(&mut buf) {
                Ok(0) => return Ok(format!("{:x}", hash.finalize()) == sha256),
                Ok(n) => hash.update(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    };
    tokio::task::spawn_blocking(read).await?
}

impl MailboxDispatcher {
    /// The copy's message, with a note in its envelope of what is wrong with its file, or that it is
    /// right again.
    pub(super) async fn message(
        &self,
        env: &MailboxEnvelope,
        c: &MailboxCopy,
    ) -> Result<Message, InboundSpoolError> {
        let spool = &self.inner.spool;
        let (in_id, mailbox) = (&env.in_id, &c.mailbox.mailbox_id);
        let now = now_unix();
        // Only the server reads the bytes of one that nothing was found wrong with.
        let sha256 = env.body_damage.map(|_| env.sha256.as_str());
        match spool.open_body(in_id, env.size, sha256).await {
            Ok(Found::Whole(m)) => {
                if env.body_missing_since.is_some() || env.body_damage.is_some() {
                    tracing::info!(%in_id, "inbound: a mailbox's message is there again");
                    spool.body_missing(in_id, None).await?;
                    spool.body_damaged(in_id, None).await?;
                }
                Ok(Message::Whole(m))
            }
            Ok(Found::Gone) => {
                // One from a clock that was wrong says nothing.
                let since = env.body_missing_since.filter(|s| *s <= now);
                if since.is_some_and(|s| now - s >= LOST_AFTER) {
                    return Ok(Message::Lost);
                }
                tracing::error!(%in_id, %mailbox, "inbound: a mailbox's message is missing");
                if since.is_none() {
                    spool.body_missing(in_id, Some(now)).await?;
                }
                Ok(Message::NotNow(since.unwrap_or(now) + LOST_AFTER))
            }
            Ok(Found::Damaged(why)) => self.damaged(env, &why).await,
            Err(e) => {
                tracing::error!(%in_id, %mailbox, error = %e,
                    "inbound: a mailbox's message can't be read; kept");
                Ok(Message::NotNow(now + backoff(c.attempts)))
            }
        }
    }

    /// One more look that found it damaged.
    async fn damaged(
        &self,
        env: &MailboxEnvelope,
        why: &str,
    ) -> Result<Message, InboundSpoolError> {
        let (in_id, now) = (&env.in_id, now_unix());
        // As noted now: this try, or another copy's, may have found it right since `env` was read.
        let noted = self.inner.spool.get(in_id).await?;
        let noted = noted.and_then(|e| e.body_damage);
        let before = noted.filter(|d| d.since <= now && d.last <= now);
        let damage = match before {
            None => Damage {
                since: now,
                tries: 1,
                last: now,
            },
            Some(d) if now - d.last < APART => d,
            Some(d) => Damage {
                tries: d.tries.saturating_add(1),
                last: now,
                ..d
            },
        };
        if before != Some(damage) {
            self.inner.spool.body_damaged(in_id, Some(damage)).await?;
        }
        if damage.tries >= DAMAGED_TRIES && now - damage.since >= LOST_AFTER {
            return Ok(Message::Lost);
        }
        tracing::error!(%in_id, %why, tries = damage.tries,
            "inbound: a mailbox's message isn't what was spooled");
        Ok(Message::NotNow(now + backoff(damage.tries - 1)))
    }

    /// The server didn't take the message for what it should be, or it broke off on its way: if it is
    /// the file, when to look again.
    pub(super) async fn doubt(&self, env: &MailboxEnvelope) -> Option<u64> {
        let sha256 = Some(env.sha256.as_str());
        let found = self.inner.spool.open_body(&env.in_id, env.size, sha256);
        let Ok(Found::Damaged(why)) = found.await else {
            return None;
        };
        match self.damaged(env, &why).await {
            Ok(Message::NotNow(at)) => Some(at),
            Ok(Message::Lost) => Some(now_unix()),
            Ok(Message::Whole(_)) => None,
            Err(e) => {
                tracing::error!(in_id = %env.in_id, error = %e, "inbound: noting a damaged body failed");
                None
            }
        }
    }
}

#[cfg(test)]
#[path = "body_tests.rs"]
mod tests;
