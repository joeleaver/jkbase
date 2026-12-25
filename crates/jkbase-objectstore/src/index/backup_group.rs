//! Small files go off-host in groups that share their commits (the server's `send_group`): each
//! step of [`super::backup_send`] in one transaction for all of a group. What is decided stays
//! decided by the file. A step is done for all of them or for none, so one row that can't be
//! written stops the step, not the files: the caller takes them one by one then.

use super::backup_send::{begin_in, finish_in, mark_in, release_in};
use super::*;
use crate::store::{BackupJob, GroupSent, GroupUpload, MarkOutcome};

impl Index {
    /// [`begin_segment_send`](Self::begin_segment_send) of every one of `files`. Must commit before
    /// the first byte of any leaves: a crash then leaves a name to look up for each that did.
    pub fn begin_group_send(&self, files: &[GroupUpload], now: u64) -> Result<()> {
        self.write(|w| {
            for f in files {
                begin_in(w, &f.job, &f.segment, &f.file_id, f.sealed_size, now)?;
            }
            Ok(())
        })
    }

    /// [`finish_version_send`](Self::finish_version_send) of every one of `sent`, each named or not
    /// by what its own key is now, and the journal rows of segments `never` dropped: those are
    /// known not to be at the provider. The outcomes are in `sent`'s order.
    pub fn finish_group_send(
        &self,
        sent: &[GroupSent],
        never: &[String],
        now: u64,
    ) -> Result<Vec<MarkOutcome>> {
        self.write(|w| {
            let mut outcomes = Vec::with_capacity(sent.len());
            for s in sent {
                finish_in(w, &s.segment, &s.sent, s.md5, now)?;
                outcomes.push(mark_in(w, &s.job)?);
            }
            let mut pending = w.open_table(SEND_PENDING)?;
            for seg in never {
                pending.remove(seg.as_str())?;
            }
            Ok(outcomes)
        })
    }

    /// [`release_job`](Self::release_job) of every one of `jobs`.
    pub fn release_jobs(&self, jobs: &[BackupJob]) -> Result<usize> {
        self.write(|w| {
            jobs.iter()
                .try_fold(0, |n, job| Ok(n + release_in(w, job)?))
        })
    }
}
