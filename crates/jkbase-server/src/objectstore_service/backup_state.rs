//! What a project's owner is told of files that wait to go off-host: the engine's own figures,
//! and why they wait, which only the sender knows ([`crate::offsite::files_send`]), but for the
//! unreadable ones, which it marks in the engine. It says so here as each of its passes ends, in
//! memory: after a restart they are merely queued until the first pass finds out more.

use super::ObjectStoreService;
use jkbase_common::backup::{FilesWaiting, LastCopy, WaitingFile, WaitingFilesPage, WaitingWhy};
use jkbase_control::api::{FilesBackup, WaitingRefused};
use jkbase_objectstore::{ObjectError, ObjectStore};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// The sender's word on why files wait.
#[derive(Default)]
pub(super) struct BackupState {
    /// Backups run on this server at all.
    on: AtomicBool,
    /// Nothing can be sent, for any project.
    stopped: AtomicBool,
    /// What held each project's last pass up, if something did, and the sealed bytes the
    /// owner's limit refused, if it was that. Written under the project's write gate, so a
    /// delete, which drains it, forgets the last word.
    held_up: Mutex<HashMap<String, (WaitingWhy, Option<u64>)>>,
}

impl BackupState {
    pub(super) fn forget(&self, project_id: &str) {
        self.held_up.lock().unwrap().remove(project_id);
    }

    fn why(&self, project_id: &str) -> (WaitingWhy, Option<u64>) {
        if self.stopped.load(Relaxed) {
            return (WaitingWhy::SendingFailing, None);
        }
        let held_up = self.held_up.lock().unwrap();
        held_up
            .get(project_id)
            .copied()
            .unwrap_or((WaitingWhy::Queued, None))
    }
}

impl ObjectStoreService {
    /// This server backs up: from now on owners are shown what waits.
    pub(crate) fn backups_on(&self) {
        self.backup_state.on.store(true, Relaxed);
    }

    /// Whether nothing at all can be sent, as of this round.
    pub(crate) fn backups_stopped(&self, stopped: bool) {
        self.backup_state.stopped.store(stopped, Relaxed);
    }

    /// `project_id`'s pass ended, held up by `why` if it was, `refused` being the sealed bytes
    /// that didn't fit in its owner's limit. The caller is still in its gate.
    pub(crate) fn backup_held_up(
        &self,
        project_id: &str,
        why: Option<WaitingWhy>,
        refused: Option<u64>,
    ) {
        let mut held_up = self.backup_state.held_up.lock().unwrap();
        match why {
            Some(why) => held_up.insert(project_id.to_string(), (why, refused)),
            None => held_up.remove(project_id),
        };
    }

    /// A booking for one of `project_id`'s files was granted: the limit no longer holds up what
    /// it refused before, though the booking itself now counts against it. What else the last
    /// pass met stands till this one ends. The caller is in its gate.
    pub(crate) fn backup_booked(&self, project_id: &str) {
        let mut held_up = self.backup_state.held_up.lock().unwrap();
        if matches!(held_up.get(project_id), Some((WaitingWhy::LimitReached, _))) {
            held_up.remove(project_id);
        }
    }

    /// `project_id`'s store for one read, with `read`'s result; `None` without a root. Under
    /// the write gate, so a delete can't remove the root meanwhile.
    async fn read_store<T, F>(
        &self,
        project_id: &str,
        read: impl FnOnce(Arc<ObjectStore>) -> F,
    ) -> Result<Option<T>, WaitingRefused>
    where
        F: Future<Output = Result<T, ObjectError>>,
    {
        let Some(_gate) = self.gates.try_enter(project_id) else {
            return Err(WaitingRefused::Failed(
                "the project is being deleted".into(),
            ));
        };
        let store = match self.pass_store(project_id).await {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(None),
            Err(e) => return Err(WaitingRefused::Failed(format!("{e:#}"))),
        };
        let out = read(store.clone()).await;
        self.close_store(store).await;
        out.map(Some).map_err(|e| match e {
            ObjectError::InvalidArgument(_) => WaitingRefused::BadCursor,
            e => WaitingRefused::Failed(e.to_string()),
        })
    }

    pub(super) async fn files_waiting(
        &self,
        project_id: &str,
    ) -> Result<Option<FilesBackup>, String> {
        if !self.backup_state.on.load(Relaxed) {
            return Ok(None);
        }
        let read = self.read_store(project_id, |s| async move { s.backup_standing().await });
        let Some(now) = read.await.map_err(|e| format!("{e:?}"))? else {
            let files = FilesWaiting {
                copy: LastCopy::NoStore,
                ..FilesWaiting::default()
            };
            return Ok(Some(FilesBackup {
                files,
                refused_bytes: None,
            }));
        };
        let (w, tier) = (now.waiting, now.tier);
        let (why, refused_bytes) = match w.files {
            0 => (None, None),
            // The engine's word, so a restart doesn't lose it.
            n if n == w.unreadable => (Some(WaitingWhy::Unreadable), None),
            _ => {
                let (why, refused) = self.backup_state.why(project_id);
                (Some(why), refused)
            }
        };
        // With no bytes to move they are empty files, which are sent like any other.
        let to_move = tier.slow_pending_bytes > 0;
        let files = FilesWaiting {
            copy: match now.copied_seq == Some(now.copy_seq) {
                true => LastCopy::Current,
                false => LastCopy::Behind,
            },
            files: w.files,
            bytes: w.bytes,
            since_unix: w.since_unix,
            why,
            unreadable_files: w.unreadable,
            slow_pending_files: if to_move {
                tier.slow_pending_objects
            } else {
                0
            },
            slow_pending_bytes: tier.slow_pending_bytes,
            slow_files: tier.slow_objects.saturating_sub(tier.slow_pending_objects),
            slow_bytes: tier.slow_bytes,
        };
        Ok(Some(FilesBackup {
            files,
            refused_bytes,
        }))
    }

    pub(super) async fn files_waiting_page(
        &self,
        project_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<WaitingFilesPage, WaitingRefused> {
        if !self.backup_state.on.load(Relaxed) {
            return Ok(WaitingFilesPage::default());
        }
        let read = self.read_store(project_id, |s| async move {
            s.waiting_page(cursor, limit).await
        });
        let page = read.await?.unwrap_or_default();
        let files = page.files.into_iter().map(|f| WaitingFile {
            bucket: f.bucket,
            key: f.key,
            bytes: f.bytes,
            since_unix: f.since_unix,
            older_sent: f.older_sent,
            unreadable: f.unreadable,
            altered: f.altered,
        });
        Ok(WaitingFilesPage {
            on: true,
            files: files.collect(),
            next: page.next,
        })
    }
}
