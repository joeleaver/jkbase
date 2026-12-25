//! Mail accepted for managed mailboxes, on disk until the server says that a copy is delivered,
//! deleted or purged (docs/managed-mailboxes-design.md §5.4).
//!
//! Apart from the apps' spool ([`crate::inbound::spool`]), in a directory of its own: copies here may
//! wait for weeks, which must not slow the apps' mail, and an older build of the edge leaves the
//! directory alone, where it would drop such a copy at the server's first refusal. The writing is
//! the same: body, then envelope, then `250`; envelope gone, then body.
//!
//! **Ceilings.** A message costs what it takes on disk, its row included, once in the host's total
//! and once for each of:
//! - its mailbox, which may have a quarter of the project's ceiling, set-aside copies included;
//! - the project, whose ceiling its apps' and outbound mail share. Set-aside copies don't count;
//! - the project's mailboxes together, set-aside copies included: [`WITH_ASIDE`] times the ceiling, so
//!   that mail set aside in many mailboxes can't take the host's spool from everybody.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context as _;
use bytes::Bytes;
use jkbase_common::mail_inbound::MailboxTarget;
use jkbase_substrate::redb_control::RedbControlStore;
use jkbase_substrate::{ControlStore, Guard, Write};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::Taken;
use crate::inbound::bodies::{Bodies, valid_in_id};
use crate::inbound::spool::InboundSpoolError;
use crate::spool_budget::{Over, SpoolBudget};

const ENVELOPES: &str = "in";
/// Files take whole blocks.
const BLOCK: u64 = 4096;
/// A project's mailboxes may have this many times its ceiling, copies set aside included.
const WITH_ASIDE: u64 = 2;

/// A message for one mailbox, however many of its addresses it was sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxCopy {
    /// Whose spool ceiling it counts in; the server goes by `mailbox` alone.
    pub project_id: String,
    /// The project's owner: the fairness key, nothing more.
    pub tenant: String,
    pub mailbox: MailboxTarget,
    /// As received in RCPT TO.
    pub recipients: Vec<String>,
    pub attempts: u32,
    pub next_attempt_unix: u64,
    /// The server set it aside: asked for seldom, and not in the project's ceiling.
    #[serde(default)]
    pub set_aside: bool,
}

/// One spooled message's metadata. No subject, no body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxEnvelope {
    pub in_id: String,
    pub envelope_from: String,
    pub remote_ip: String,
    pub received_unix: u64,
    /// The `Authentication-Results` value we prepended, one line.
    pub auth_results: String,
    pub size: u64,
    pub sha256: String,
    /// What it costs in every ceiling; [`MailboxSpool::accept`] sets it.
    pub cost: u64,
    /// The server has its record: copies may be delivered.
    pub reported: bool,
    pub copies: Vec<MailboxCopy>,
}

/// A mailbox's queue, and its key in the budget. No project's name has a `|`.
pub fn mailbox_key(t: &MailboxTarget) -> String {
    format!("{}|{}", t.mbx_id, t.mailbox_id)
}

fn plane_key(t: &MailboxTarget) -> String {
    format!("{}|", t.mbx_id)
}

/// What a message of `size` bytes with a row of `row` takes on disk, about.
pub fn cost_of(size: u64, row: u64) -> u64 {
    size.next_multiple_of(BLOCK) + row.next_multiple_of(BLOCK)
}

/// The ceilings mail for `t` counts in, with what each allows.
pub fn ceilings(t: &Taken) -> [(String, u64); 3] {
    [
        (mailbox_key(&t.mailbox), t.mailbox_queued_bytes_max),
        (
            plane_key(&t.mailbox),
            t.queued_bytes_max.saturating_mul(WITH_ASIDE),
        ),
        (t.project_id.clone(), t.queued_bytes_max),
    ]
}

impl MailboxEnvelope {
    /// Whom its cost is charged to now.
    fn charged(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for c in &self.copies {
            out.insert(mailbox_key(&c.mailbox));
            out.insert(plane_key(&c.mailbox));
            if !c.set_aside {
                out.insert(c.project_id.clone());
            }
        }
        out
    }
}

/// A message whose write failed, and whose undoing did too: it may be in the store or not.
struct Unsure {
    in_id: String,
    cost: u64,
    charged: BTreeSet<String>,
}

pub struct MailboxSpool {
    store: RedbControlStore,
    bodies: Bodies,
    budget: Arc<SpoolBudget>,
    /// Envelope changes are read-modify-write under this lock.
    writes: tokio::sync::Mutex<()>,
    /// Accepted since the dispatcher last looked.
    fresh: Mutex<Vec<String>>,
    pub(super) arrived: Notify,
    /// Not empty: the store takes no writes, so no mail either, until [`MailboxSpool::recover`].
    unsure: Mutex<Vec<Unsure>>,
}

fn io(e: impl std::fmt::Display) -> InboundSpoolError {
    InboundSpoolError::Io(e.to_string())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn names(charged: &BTreeSet<String>) -> Vec<&str> {
    charged.iter().map(String::as_str).collect()
}

impl MailboxSpool {
    /// Open (creating) the spool in `dir`, delete bodies no envelope names, and count what's there
    /// into `budget`.
    pub async fn open(dir: impl AsRef<Path>, budget: Arc<SpoolBudget>) -> anyhow::Result<Self> {
        let dir = dir.as_ref();
        let bodies = Bodies::open(dir)?;
        let store = RedbControlStore::open(dir.join("mailbox.redb"))
            .context("opening the mailbox spool's envelope store")?;
        // By key: the body of a row this build can't read stays too.
        let rows = store.scan_prefix(ENVELOPES, b"").await?;
        let live = rows
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        bodies.sweep(&live)?;
        let spool = MailboxSpool {
            store,
            bodies,
            budget,
            writes: tokio::sync::Mutex::new(()),
            fresh: Mutex::new(Vec::new()),
            arrived: Notify::new(),
            unsure: Mutex::new(Vec::new()),
        };
        for e in spool.all().await? {
            spool.budget.restore(e.cost, e.cost, &names(&e.charged()));
        }
        Ok(spool)
    }

    /// Spool one message. `ceilings`: those of every recipient ([`ceilings`]). `Ok` = durable: the
    /// caller may answer `250`. After an `Err` the message may still be delivered, if the store
    /// failed so that not even that can be told: twice, then, but never not at all.
    pub async fn accept(
        &self,
        mut env: MailboxEnvelope,
        ceilings: &BTreeMap<String, u64>,
        message: Vec<u8>,
    ) -> Result<(), InboundSpoolError> {
        if !valid_in_id(&env.in_id) || env.copies.is_empty() {
            return Err(io("unusable envelope"));
        }
        if !self.takes_mail() {
            return Err(io("the mailbox spool takes no writes"));
        }
        env.cost = cost_of(env.size, row(&env).len() as u64);
        let (id, cost, charged) = (env.in_id.clone(), env.cost, env.charged());
        let wanted: Vec<(&str, u64)> = charged
            .iter()
            .map(|k| (k.as_str(), ceilings.get(k).copied().unwrap_or(0)))
            .collect();
        match self.budget.reserve(cost, cost, &wanted) {
            Ok(()) => {}
            Err(Over::Host) => return Err(InboundSpoolError::HostFull),
            Err(Over::Project(p)) => return Err(InboundSpoolError::ProjectFull(p)),
        }
        if let Err(e) = self.bodies.write(&id, message).await {
            self.budget.release(cost, cost, &names(&charged));
            return Err(io(e));
        }
        let absent = Guard::Absent {
            table: ENVELOPES.into(),
            key: Bytes::from(id.clone()),
        };
        if let Err(e) = self.store.transact(vec![absent], vec![put(&env)]).await {
            // A commit that failed may still be on disk: its body goes only once the row surely
            // has.
            let unsure = Unsure {
                in_id: id,
                cost,
                charged,
            };
            if let Err(unsure) = self.undo(unsure).await {
                tracing::error!(in_id = %unsure.in_id, error = %e,
                    "inbound: the mailbox spool can't be written; mailboxes take no mail");
                lock(&self.unsure).push(unsure);
            }
            return Err(io(e));
        }
        lock(&self.fresh).push(id);
        self.arrived.notify_one();
        Ok(())
    }

    async fn undo(&self, u: Unsure) -> Result<(), Unsure> {
        if self.delete_row(&u.in_id).await.is_err() {
            return Err(u);
        }
        self.remove_body(&u.in_id).await;
        self.budget.release(u.cost, u.cost, &names(&u.charged));
        Ok(())
    }

    /// `false` after a write that failed beyond undoing.
    pub fn takes_mail(&self) -> bool {
        lock(&self.unsure).is_empty()
    }

    /// Try to undo what couldn't be; once all is, mail is taken again.
    pub(super) async fn recover(&self) {
        loop {
            let Some(u) = lock(&self.unsure).pop() else {
                return;
            };
            if let Err(u) = self.undo(u).await {
                lock(&self.unsure).push(u);
                return;
            }
        }
    }

    /// The ids accepted since the last call.
    pub(super) fn take_fresh(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.fresh))
    }

    /// Every envelope, in id order. An unreadable row is left in place and logged, never dropped.
    pub async fn all(&self) -> Result<Vec<MailboxEnvelope>, InboundSpoolError> {
        let rows = self.store.scan_prefix(ENVELOPES, b"").await.map_err(io)?;
        let mut out = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            match serde_json::from_slice(&v) {
                Ok(e) => out.push(e),
                Err(e) => tracing::error!(key = %String::from_utf8_lossy(&k), error = %e,
                    "mailbox spool: unreadable envelope left in place"),
            }
        }
        Ok(out)
    }

    pub async fn read_body(&self, in_id: &str) -> std::io::Result<Vec<u8>> {
        self.bodies.read(in_id).await
    }

    /// The envelope as stored now.
    pub async fn get(&self, in_id: &str) -> Result<Option<MailboxEnvelope>, InboundSpoolError> {
        let v = self.store.get(ENVELOPES, in_id.as_bytes()).await;
        v.map_err(io)?
            .map(|v| serde_json::from_slice(&v))
            .transpose()
            .map_err(|e| io(format!("unreadable envelope: {e}")))
    }

    /// Change a message's envelope and what it is charged to. With no copy left it is removed.
    async fn change(
        &self,
        in_id: &str,
        change: impl FnOnce(&mut MailboxEnvelope),
    ) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        let Some(old) = self.get(in_id).await? else {
            return Ok(());
        };
        let mut new = old.clone();
        change(&mut new);
        if new == old {
            return Ok(());
        }
        let done = new.copies.is_empty();
        if done {
            self.delete_row(in_id).await?;
        } else {
            let present = Guard::Present {
                table: ENVELOPES.into(),
                key: Bytes::from(in_id.to_string()),
            };
            let written = self.store.transact(vec![present], vec![put(&new)]).await;
            written.map_err(io)?;
        }
        let (was, is) = (old.charged(), new.charged());
        let host = if done { old.cost } else { 0 };
        let gone: Vec<&str> = was.difference(&is).map(String::as_str).collect();
        let back: Vec<&str> = is.difference(&was).map(String::as_str).collect();
        self.budget.release(host, old.cost, &gone);
        self.budget.restore(0, old.cost, &back);
        if done {
            self.remove_body(in_id).await;
        }
        Ok(())
    }

    /// The server has its record of the message.
    pub async fn mark_reported(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        self.change(in_id, |e| e.reported = true).await
    }

    /// The server said that the copy is delivered, deleted or purged. Nothing else removes one.
    pub async fn finish_copy(&self, in_id: &str, mailbox: &str) -> Result<(), InboundSpoolError> {
        self.change(in_id, |e| {
            e.copies.retain(|c| mailbox_key(&c.mailbox) != mailbox)
        })
        .await
    }

    /// The copy stays: due again at `at`, one more try behind it. `set_aside`: what the server said
    /// of that, if it did.
    pub async fn keep_copy(
        &self,
        in_id: &str,
        mailbox: &str,
        at: u64,
        set_aside: Option<bool>,
    ) -> Result<(), InboundSpoolError> {
        self.change(in_id, |e| {
            for c in &mut e.copies {
                if mailbox_key(&c.mailbox) == mailbox {
                    // Asked for again after it was set aside, it starts anew.
                    c.attempts = match set_aside {
                        Some(true) => 0,
                        _ => c.attempts.saturating_add(1),
                    };
                    c.next_attempt_unix = at;
                    c.set_aside = set_aside.unwrap_or(c.set_aside);
                }
            }
        })
        .await
    }

    async fn delete_row(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        let gone = Write::Delete {
            table: ENVELOPES.into(),
            key: Bytes::from(in_id.to_string()),
        };
        self.store.transact(vec![], vec![gone]).await.map_err(io)
    }

    /// Of a message whose row is gone: one that can't be removed now is at the next open.
    async fn remove_body(&self, in_id: &str) {
        if let Err(e) = self.bodies.remove(in_id).await {
            tracing::error!(%in_id, error = %e, "mailbox spool: a body can't be removed");
        }
    }
}

fn row(env: &MailboxEnvelope) -> Vec<u8> {
    serde_json::to_vec(env).expect("envelope serializes")
}

fn put(env: &MailboxEnvelope) -> Write {
    Write::Put {
        table: ENVELOPES.into(),
        key: Bytes::from(env.in_id.clone()),
        value: Bytes::from(row(env)),
    }
}

#[cfg(test)]
#[path = "spool_tests.rs"]
mod tests;
