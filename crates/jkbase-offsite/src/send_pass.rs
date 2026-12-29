//! One pass over a project's queue ([`super::files_send`], steps 3 to 5): which versions go next,
//! whether together ([`super::send_group`]) or, here, one alone, and what is left of each that
//! couldn't be named.

use super::files_ledger::{Held, Incarnation, hand_over_sent, let_go};
use super::files_send::{FilesCtx, FilesState, MAX_FAILURES_IN_A_ROW, SendReport, version};
use super::send_version::{Retries, Sent, Unread, sealed_bytes, send_version, unreadable};
use anyhow::{Context, Result};
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_objectstore::{BackupJob, ObjectStore};
use jkbase_pace::ReadLimit;
use jkbase_seal::DataKey;
use jkbase_storage::objectstore_service::ObjectStoreService;
use std::collections::VecDeque;
use tokio::time::Instant;
use tracing::warn;

/// Versions let go of while live, per incarnation, kept to release once they no longer are;
/// past it the incarnation is swept again instead.
const MAX_LOOSE: usize = 256;

/// A version's bucket, key and change.
pub(super) type Version = (String, String, u64);

/// Wait until commits are paid for with `bytes` of `limit` (`files_send`'s step 5). False, at once,
/// if a delete begins to drain the project first.
pub(super) async fn pay(limit: &ReadLimit, gate: &ProjectWriteGuard, bytes: u64) -> bool {
    tokio::select! {
        biased;
        _ = gate.draining() => false,
        () = limit.take(bytes) => true,
    }
}

/// A pass under way.
pub(super) struct Pass<'a> {
    pub(super) ctx: FilesCtx<'a>,
    pub(super) svc: &'a ObjectStoreService,
    pub(super) store: &'a ObjectStore,
    pub(super) inc: &'a Incarnation,
    pub(super) key: &'a DataKey,
    pub(super) gate: &'a ProjectWriteGuard,
    pub(super) state: &'a mut FilesState,
    pub(super) report: SendReport,
    pub(super) began: Instant,
    /// Versions that failed since one was sent, and what the look-ups say of the provider before.
    pub(super) in_a_row: u64,
    pub(super) retries: Retries,
}

impl Pass<'_> {
    /// Send the first of `queue`, and those after it that may go with it. Returns the versions
    /// dealt with, or `None` if the pass is over.
    pub(super) async fn next(
        &mut self,
        queue: &mut VecDeque<BackupJob>,
    ) -> Result<Option<Vec<Version>>> {
        if self.over() {
            return Ok(None);
        }
        let together = self.together(queue).await;
        if together > 1 {
            let jobs: Vec<_> = queue.drain(..together).collect();
            let went = jobs.iter().map(version).collect();
            return Ok(self.group(jobs).await?.then_some(went));
        }
        let Some(job) = queue.pop_front() else {
            return Ok(Some(Vec::new()));
        };
        if job.unreadable_unix.is_some() && !self.retries.more() {
            return Ok(Some(Vec::new())); // the next batch passes over it
        }
        let went = vec![version(&job)];
        Ok(self.one(job).await?.then_some(went))
    }

    /// Whether the pass has done what it may.
    pub(super) fn over(&mut self) -> bool {
        if self.in_a_row >= MAX_FAILURES_IN_A_ROW {
            return true;
        }
        let limits = &self.ctx.limits;
        // Retries in vain alone don't use the time up: one long read an hour could then keep
        // every other file from its turn. Past it no more of them are due.
        let only_vain = self.retries.vain > 0 && self.report.tried == self.retries.vain;
        let up = self.report.tried >= limits.versions
            || self.report.bytes >= limits.bytes
            || (self.out_of_time() && !only_vain);
        self.report.cut |= up;
        up
    }

    pub(super) fn out_of_time(&self) -> bool {
        self.began.elapsed() >= self.ctx.limits.wall
    }

    /// Send `job` alone. False if the pass ends with it.
    pub(super) async fn one(&mut self, mut job: BackupJob) -> Result<bool> {
        let (ctx, store, inc, gate) = (self.ctx, self.store, self.inc, self.gate);
        let marked = job.unreadable_unix.is_some();
        self.report.tried += 1;
        let start = Instant::now();
        let files_before = self.report.files;
        let opened = tokio::select! {
            biased;
            _ = gate.draining() => None,
            o = unreadable(store, &mut job, ctx.sender.read_limit()) => Some(o),
        };
        let read_again = marked && matches!(opened, Some(Ok(None)));
        let gone = read_again && !store.note_unreadable(&job, None).await?;
        let mut held = None;
        let sent = match opened {
            None => None,
            Some(Err(e)) => Some(Err(e)),
            Some(Ok(Some(unread))) => Some(Ok(Sent::Unread(unread))),
            Some(Ok(None)) if gone => {
                self.retries.readable();
                Some(Ok(Sent::Gone)) // and stands at no limit
            }
            Some(Ok(None)) => {
                if marked {
                    self.retries.readable();
                    if self.out_of_time() {
                        self.report.cut = true; // it goes in the next, in its old place
                        return Ok(false);
                    }
                }
                if job.uploaded.len() < job.segments.len() {
                    let bytes = sealed_bytes(&job)?;
                    held = Held::take(ctx.control, inc.owner(), bytes, 1)?;
                    if held.is_none() {
                        self.report.refused = Some(bytes);
                        return Ok(false);
                    }
                    self.svc.backup_booked(&inc.id);
                }
                let report = &mut self.report;
                tokio::select! {
                    biased;
                    // A delete is waiting: let go now. An upload cut off here stays journalled;
                    // the let-go below counts it and every file sent for the version.
                    _ = gate.draining() => None,
                    s = send_version(ctx.sender, store, self.key, job.clone(), report) => Some(s),
                }
            }
        };
        let sent = match sent {
            Some(Ok(Sent::Marked)) => {
                self.report.ledger |= hand_over_sent(ctx.control, store, inc, held)
                    .await
                    .context("handing a named version to the ledger")?;
                // One named for uploads found to have arrived says nothing of the provider now.
                if self.report.files > files_before {
                    self.in_a_row = 0;
                }
                return Ok(self.pay(ctx.file_charge).await);
            }
            Some(Ok(Sent::Unread(u))) => Some(Ok(Some(u))),
            Some(Ok(Sent::Gone)) => Some(Ok(None)),
            Some(Err(e)) => Some(Err(e)),
            None => None,
        };
        if !self
            .let_go(std::slice::from_ref(&job), held, sent.is_none())
            .await?
        {
            return Ok(false);
        }
        let uploaded = self.report.files > files_before;
        let pays = match sent {
            None => return Ok(false),
            Some(Ok(Some(u))) => {
                let kept = !job.uploaded.is_empty() || uploaded;
                if self.unread(&u, job, kept).await? {
                    if marked {
                        self.retries.failed(start.elapsed());
                    }
                    uploaded || !marked
                } else {
                    uploaded
                }
            }
            Some(Ok(None)) => {
                self.report.stale += 1;
                uploaded
            }
            Some(Err(e)) => {
                self.in_a_row += 1;
                self.failed(&e, job);
                true
            }
        };
        Ok(!pays || self.pay(ctx.file_charge).await)
    }

    /// Let go of `jobs` ([`let_go`]) and settle `held`. False if a delete `drains` the project,
    /// which counts what this couldn't, before the root goes.
    pub(super) async fn let_go(
        &mut self,
        jobs: &[BackupJob],
        held: Option<Held<'_>>,
        drains: bool,
    ) -> Result<bool> {
        self.report.interrupted |= drains;
        match let_go(self.ctx.control, self.store, self.inc, jobs, held).await {
            Ok(changed) => self.report.ledger |= changed,
            Err(_) if drains => {}
            Err(e) => return Err(e.context("counting a let-go version's files")),
        }
        Ok(!drains)
    }

    /// `job`, let go of, couldn't be read, or isn't what was stored: mark it so, its uploads, if
    /// `kept`, waiting for the retry. False if an overwrite or a delete replaced it: the tenant's
    /// change, no failure.
    pub(super) async fn unread(&mut self, u: &Unread, job: BackupJob, kept: bool) -> Result<bool> {
        if !u.note(self.store, &job, self.retries.now).await? {
            self.report.stale += 1;
            return Ok(false);
        }
        u.report(&self.inc.id, &mut self.report);
        if kept {
            self.keep_loose(job);
        }
        Ok(true)
    }

    /// `job`, let go of, failed to send.
    pub(super) fn failed(&mut self, e: &anyhow::Error, job: BackupJob) {
        self.report.failed += 1;
        warn!(project = %self.inc.id, bucket = %job.bucket, error = %format!("{e:#}"),
            "off-host files: a version failed to send; retried next pass");
        self.keep_loose(job);
    }

    /// [`pay`] for commits with `bytes`. False if the pass ends with that.
    pub(super) async fn pay(&mut self, bytes: u64) -> bool {
        let paid = pay(self.ctx.sender.read_limit(), self.gate, bytes).await;
        self.report.interrupted |= !paid;
        paid
    }

    /// `job` was let go of while live: its uploads, kept for the retry, go to the outbox once it no
    /// longer is.
    fn keep_loose(&mut self, job: BackupJob) {
        let tag = self.inc.tag();
        let loose = self.state.loose.entry(tag.clone()).or_default();
        if loose.iter().any(|j| version(j) == version(&job)) {
            // From an earlier try: each more would bring the next sweep nearer.
        } else if loose.len() < MAX_LOOSE {
            loose.push(job);
        } else {
            self.state.settled.remove(&tag);
        }
    }
}
