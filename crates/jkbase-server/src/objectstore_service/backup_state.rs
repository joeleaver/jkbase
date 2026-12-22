//! What a project's owner is told of files that wait to go off-host: the engine's own figures,
//! and why they wait, which only the sender knows ([`crate::offsite::files_send`]). It says so
//! here as each of its passes ends, in memory: after a restart they are merely queued until
//! the first pass finds out more.

use super::ObjectStoreService;
use jkbase_common::backup::{FilesWaiting, WaitingFile, WaitingFilesPage, WaitingWhy};
use jkbase_control::api::WaitingRefused;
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
    /// What held each project's last pass up, if something did. Written under the project's
    /// write gate, so a delete, which drains it, forgets the last word.
    held_up: Mutex<HashMap<String, WaitingWhy>>,
}

impl BackupState {
    pub(super) fn forget(&self, project_id: &str) {
        self.held_up.lock().unwrap().remove(project_id);
    }

    fn why(&self, project_id: &str) -> WaitingWhy {
        if self.stopped.load(Relaxed) {
            return WaitingWhy::SendingFailing;
        }
        let held_up = self.held_up.lock().unwrap();
        held_up
            .get(project_id)
            .copied()
            .unwrap_or(WaitingWhy::Queued)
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

    /// `project_id`'s pass ended, held up by `why` if it was. The caller is still in its gate.
    pub(crate) fn backup_held_up(&self, project_id: &str, why: Option<WaitingWhy>) {
        let mut held_up = self.backup_state.held_up.lock().unwrap();
        match why {
            Some(why) => held_up.insert(project_id.to_string(), why),
            None => held_up.remove(project_id),
        };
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
    ) -> Result<Option<FilesWaiting>, String> {
        if !self.backup_state.on.load(Relaxed) {
            return Ok(None);
        }
        let read = self.read_store(project_id, |s| async move {
            Ok((s.waiting_files().await?, s.tier_usage().await?))
        });
        let Some((w, tier)) = read.await.map_err(|e| format!("{e:?}"))? else {
            return Ok(Some(FilesWaiting::default()));
        };
        Ok(Some(FilesWaiting {
            files: w.files,
            bytes: w.bytes,
            since_unix: w.since_unix,
            why: (w.files > 0).then(|| self.backup_state.why(project_id)),
            slow_pending_files: tier.slow_pending_objects,
            slow_pending_bytes: tier.slow_pending_bytes,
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
            older_backed_up: f.older_backed_up,
        });
        Ok(WaitingFilesPage {
            on: true,
            files: files.collect(),
            next: page.next,
        })
    }
}
