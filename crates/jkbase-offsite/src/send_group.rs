//! Small files go in groups that share their commits ([`super::files_send`], step 3): alone, each
//! costs four, flushed to disk, which for a file of a few KB is nearly all its cost.
//!
//! 1. One booking for the sum. If that doesn't fit, they go one by one, oldest first, so the limit
//!    refuses the same file it would without groups.
//! 2. Every file's id and sealed size journalled, in one commit, before the first byte of any.
//! 3. Each uploaded and checked as one alone is, **one after the other**: they are read under one
//!    limit, so several at once would be read no sooner, and would take a sealed copy each in the
//!    work dir. And a delete's drain, or a crash, then cuts off one at most.
//! 4. In one commit, each file recorded and its version named or not by what its own key is by
//!    then, and the rows of those that never left dropped. If that commit fails, one each: a row
//!    that can't be written keeps no other file from being recorded, and is looked up next pass.
//!    Those commits are paid for too.
//! 5. The files of versions not named counted in the tail ([`let_go`]), the outbox after them, then
//!    the named total and the booking in one commit.
//!
//! So nothing is recorded or named that the provider didn't confirm, and at every step each upload
//! begun is in the journal, recorded, or in the tail. A crash after step 2 leaves up to a group in
//! doubt, where it was one file: each is looked up ([`super::files_resolve`]).
//!
//! **A group doesn't stretch a turn:** past its time, or after three failures in a row, no other
//! upload begins; what was sent is recorded, and the rest go another time.
//!
//! [`let_go`]: super::files_ledger::let_go

use super::files_ledger::Held;
use super::files_send::MAX_FAILURES_IN_A_ROW;
use super::send_pass::Pass;
use super::send_version::{Put, Unread, put_segment, sealed_bytes, unread, unreadable};
use anyhow::Result;
use jkbase_control::store::Usage;
use jkbase_objectstore::{BackupJob, GroupSent, GroupUpload, MarkOutcome};
use jkbase_seal::ObjectId;
use std::collections::VecDeque;
use tracing::warn;

/// Files in a group. Each more saves less: at 16 a file's share of the flushes is a quarter of
/// one, and most of what is left is its own rows. And a crash leaves as many in doubt: well under
/// what one pass looks up ([`LookUps`](super::files_resolve::LookUps)).
pub(super) const GROUP_FILES: usize = 16;
/// Sealed bytes in a group: about what is read of the disk in the time its commits are charged for,
/// so that larger files, which gain little, don't keep small ones' booking waiting.
pub(super) const GROUP_BYTES: u64 = 8_000_000;

/// Files after a group's first count this much of a commit set's charge each. One sent alone costs
/// some 26 pages and four flushes; with thousands of files in the index each further one adds 2.4
/// pages if their keys follow each other, more as the index grows, and two to three times that if the
/// keys lie scattered or are long, as each file's rows are then on pages of their own: so an eighth,
/// not the eleventh.
const EACH_FURTHER: u64 = 8;
/// Commits a file sent alone takes.
const ALONE: u64 = 4;

/// What `files` sent together count against the read limit where one alone counts `alone`.
fn charge(alone: u64, files: usize) -> u64 {
    alone.saturating_add((alone / EACH_FURTHER).saturating_mul(files.saturating_sub(1) as u64))
}

/// What became of a member.
enum Went {
    Sent(MarkOutcome),
    Unread(Unread),
    /// It may have arrived, or did and couldn't be recorded; or this server had no means to read
    /// it.
    Failed(anyhow::Error),
    /// A delete's drain cut its upload off.
    Cut,
    /// The group ended before its turn came.
    Left,
}

/// Whether `job` may share its commits.
fn small(job: &BackupJob) -> bool {
    job.segments.len() == 1 && job.uploaded.is_empty() && job.unreadable_unix.is_none()
}

impl Pass<'_> {
    /// How many of `queue`'s first go together: in order, so none older waits for one younger. One
    /// that doesn't open ends them, to be dealt with alone.
    pub(super) async fn together(&self, queue: &mut VecDeque<BackupJob>) -> usize {
        let turn = self.ctx.limits.versions.saturating_sub(self.report.tried);
        let most = GROUP_FILES.min(usize::try_from(turn).unwrap_or(usize::MAX));
        let (mut n, mut bytes) = (0, 0u64);
        for job in queue.iter_mut().take(most) {
            let Some(size) = small(job).then(|| sealed_bytes(job).ok()).flatten() else {
                break;
            };
            bytes = bytes.saturating_add(size);
            if bytes > GROUP_BYTES {
                break;
            }
            let opened = unreadable(self.store, job, self.ctx.sender.read_limit()).await;
            if !matches!(opened, Ok(None)) {
                break;
            }
            n += 1;
        }
        n
    }

    /// Send `jobs` together (module docs). False if the pass ends with them.
    pub(super) async fn group(&mut self, jobs: Vec<BackupJob>) -> Result<bool> {
        let charge = charge(self.ctx.file_charge, jobs.len());
        let (ctx, store) = (self.ctx, self.store);
        let mut files = Vec::with_capacity(jobs.len());
        let mut ids = Vec::with_capacity(jobs.len());
        let mut ask = Usage::default();
        for job in &jobs {
            let (id, sealed_size) = (ObjectId::random(), sealed_bytes(job)?);
            ask.bytes += sealed_size;
            ask.files += 1;
            files.push(GroupUpload {
                job: job.clone(),
                segment: job.segments[0].id.clone(),
                file_id: id.to_hex(),
                sealed_size,
            });
            ids.push(id);
        }
        let Some(held) = Held::take_together(ctx.control, self.inc.owner(), ask)? else {
            return self.each(jobs).await;
        };
        self.svc.backup_booked(&self.inc.id);
        if let Err(e) = store.begin_group_send(files).await {
            warn!(project = %self.inc.id, error = %format!("{e:#}"),
                "off-host files: small files couldn't be begun together; sent one by one");
            // Nothing was begun, unless the commit failed after all of it was written.
            self.let_go(&jobs, Some(held), false).await?;
            return self.each(jobs).await;
        }

        let mut went = Vec::with_capacity(jobs.len());
        let mut sent = Vec::new();
        let mut never = Vec::new();
        for (n, (job, id)) in jobs.iter().zip(ids).enumerate() {
            let late = n > 0 && self.out_of_time();
            self.report.cut |= late;
            if late || self.report.interrupted || self.in_a_row >= MAX_FAILURES_IN_A_ROW {
                never.push(job.segments[0].id.clone());
                went.push(Went::Left);
                continue;
            }
            self.report.tried += 1;
            let put = tokio::select! {
                biased;
                _ = self.gate.draining() => None,
                p = put_segment(ctx.sender, store, self.key, job, 0, id) => Some(p),
            };
            went.push(match put {
                None => {
                    self.report.interrupted = true;
                    Went::Cut
                }
                Some(Put::Done(file, md5)) => {
                    self.in_a_row = 0;
                    self.report.files += 1;
                    self.report.bytes += file.sealed_size;
                    sent.push(GroupSent {
                        job: job.clone(),
                        segment: job.segments[0].id.clone(),
                        sent: file,
                        md5,
                    });
                    Went::Sent(MarkOutcome::Stale) // until it is recorded, below
                }
                Some(Put::Local(e)) => {
                    never.push(job.segments[0].id.clone());
                    match unread(&job.segments[0], e) {
                        Ok(u) => Went::Unread(u),
                        Err(e) => {
                            self.in_a_row += 1;
                            Went::Failed(e)
                        }
                    }
                }
                Some(Put::Doubt(e)) => {
                    self.in_a_row += 1;
                    Went::Failed(e)
                }
            });
        }

        let (outcomes, commits) = self.record(sent, never).await;
        let mut outcomes = outcomes.into_iter();
        let charge = charge.saturating_add((ctx.file_charge / ALONE).saturating_mul(commits));
        for w in &mut went {
            if matches!(w, Went::Sent(_)) {
                *w = match outcomes.next() {
                    Some(Ok(outcome)) => Went::Sent(outcome),
                    Some(Err(e)) => Went::Failed(e),
                    None => Went::Failed(anyhow::anyhow!("not recorded")),
                };
            }
        }
        // Whatever isn't named and settled by its own commit. Those that never left have nothing to
        // count, unless their row couldn't be dropped.
        let unnamed = |w: &Went| !matches!(w, Went::Sent(o) if *o != MarkOutcome::Altered);
        let loose: Vec<_> = jobs
            .iter()
            .zip(&went)
            .filter(|(_, w)| unnamed(w))
            .map(|(job, _)| job.clone())
            .collect();
        let drains = self.report.interrupted;
        let on = self.let_go(&loose, Some(held), drains).await?;
        for (job, w) in jobs.into_iter().zip(went) {
            match w {
                Went::Sent(outcome) => {
                    if !self.report.marked(outcome) && on {
                        self.unread(&Unread::altered(&job), job, true).await?;
                    }
                }
                Went::Unread(u) if on => {
                    self.unread(&u, job, false).await?;
                }
                Went::Failed(e) => self.failed(&e, job),
                Went::Unread(_) | Went::Cut | Went::Left => {}
            }
        }
        Ok(on && self.pay(charge).await)
    }

    /// `jobs`, that can't go together, one by one. False if the pass ends with one.
    async fn each(&mut self, jobs: Vec<BackupJob>) -> Result<bool> {
        for (n, job) in jobs.into_iter().enumerate() {
            if (n > 0 && self.over()) || !self.one(job).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Step 4: what became of each of `sent`, in order, and `never`'s rows dropped. In one commit
    /// if it can be, else in one each: returns how many commits that took besides.
    async fn record(
        &mut self,
        sent: Vec<GroupSent>,
        never: Vec<String>,
    ) -> (Vec<Result<MarkOutcome>>, u64) {
        if sent.is_empty() && never.is_empty() {
            return (Vec::new(), 0);
        }
        let store = self.store;
        match store.finish_group_send(sent.clone(), never.clone()).await {
            Ok(outcomes) => return (outcomes.into_iter().map(Ok).collect(), 0),
            Err(e) => warn!(project = %self.inc.id, error = %format!("{e:#}"),
                "off-host files: small files couldn't be recorded together; recorded one by one"),
        }
        let mut outcomes = Vec::with_capacity(sent.len());
        for s in &sent {
            let one = store.finish_version_send(&s.job, &s.segment, &s.sent, s.md5);
            outcomes.push(one.await.map_err(Into::into));
        }
        for seg in &never {
            // One that stays is asked for next pass, and found not there.
            if let Err(e) = store.abandon_segment_send(seg).await {
                warn!(project = %self.inc.id, error = %format!("{e:#}"),
                    "off-host files: an upload never begun stays journalled");
            }
        }
        (outcomes, (sent.len() + never.len()) as u64)
    }
}

#[cfg(test)]
#[path = "send_group_tests.rs"]
mod tests;
