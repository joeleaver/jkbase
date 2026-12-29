//! The server's part of the rehearsal: the backup job, and the API its own commands ask.

use super::ADMIN;
use crate::mail_vm::keeper::Keeper;
use crate::mail_vm::onbox::edge::Edge;
use crate::offsite::{self, Offsite, one_round};
use crate::platform::PlatformState;
use jkbase_control::api::{self, AppState};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{CopySchedule, Store, test_support};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub(in crate::mail_vm::onbox) struct Backups {
    store: Store,
    platform: Arc<Mutex<PlatformState>>,
    data: PathBuf,
    domain: String,
    api: u16,
    /// The job lives as long as this.
    _offsite: Offsite,
}

/// Killed once the letters of a restored queue are on record, about when they are cancelled: too short a
/// moment to be seen from outside. What it saw last is one more answer.
pub(in crate::mail_vm::onbox) fn dies_in_the_steps(store: &Store, edge: &Edge) {
    let (store, outward) = (store.clone(), edge.outward());
    std::thread::spawn(move || {
        loop {
            let plane = store.mailbox_plane("shop").unwrap().unwrap();
            if let Some(restore) = plane.restore
                && !restore.cancelled.is_empty()
            {
                let mut saw = outward();
                saw["plane"] = json!(plane.state);
                saw["through"] = json!(restore.through_unix);
                println!("\n@@{saw}");
                // SAFETY: a signal to this very process.
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

impl Backups {
    /// As main.rs starts them, once the VMs are adopted. `None` without a config: a pass without backups.
    pub(in crate::mail_vm::onbox) async fn start(
        keeper: &Arc<Keeper>,
        store: &Store,
        data: &Path,
    ) -> Option<Self> {
        let config = data.join(super::CONFIG);
        if !config.exists() {
            return None;
        }
        let domain = keeper.about.domain.clone();
        let offsite = offsite::start(Some(&config), &domain, store).unwrap()?;
        tokio::spawn(crate::disk_sweep::run(keeper.platform.clone()));
        crate::disk_copier::serve(Some(&offsite), &keeper.platform).await;

        let logs = LogStore::new(data.join("logs"));
        let mut state = AppState::new(store.clone(), logs, data.join("hosting"));
        state.mailboxes = true;
        state.admin_token = Some(ADMIN.into());
        state.platform_domain = domain.clone();
        state.backup_keys = Some(offsite.keys().clone());
        state.backup_board = Some(offsite.board().clone());
        // Whether backups are on is asked of it.
        let (gates, dir) = (Arc::default(), data.to_path_buf());
        let files = crate::boot::services::storage_service(&domain, dir, store, gates, None, None);
        offsite.serve_files(files.clone());
        state.objectstore = Some(files);
        let _ = state.mail_restores.set(keeper.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = api::router(Arc::new(state), domain.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Some(Self {
            store: store.clone(),
            platform: keeper.platform.clone(),
            data: data.to_path_buf(),
            domain,
            api: port,
            _offsite: offsite,
        })
    }

    /// What the job makes of the disk now ([`one_round`]).
    async fn round(&self) -> Value {
        let config = self.data.join("round.toml");
        let text = std::fs::read_to_string(self.data.join(super::CONFIG)).unwrap();
        let own = text.replace("/offsite\"", "/offsite-round\"");
        assert_ne!(own, text, "no work_dir of its own");
        super::private(&config, &own);
        let copier = crate::disk_copier::DiskCopier::of(&self.platform).await;
        let copier = Arc::new(copier.expect("disks that can be copied"));
        let (store, domain) = (self.store.clone(), self.domain.clone());
        let run = move || one_round::run(&config, &domain, &store, copier).unwrap();
        // A thread without a runtime, as it brings its own.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || tx.send(run()));
        rx.await.expect("a round")
    }

    pub(in crate::mail_vm::onbox) async fn does(&mut self, command: &str) -> Value {
        match command {
            "api" => json!(self.api),
            "round" => self.round().await,
            // A night goes by for this project: its last copy is a day older, so the next one is due. Works once a
            // copy: its key keeps the old time.
            later if later.starts_with("a day later ") => {
                let project = &later["a day later ".len()..];
                let plane = self.store.mailbox_plane(project).unwrap().unwrap();
                let project = self.store.get_project(project).unwrap().unwrap();
                let row = self.store.mail_disk_row(&project, &plane.mbx_id).unwrap();
                let (item, _) = row.expect("its item");
                let last = CopySchedule::Nightly;
                let last = self
                    .store
                    .latest_backup_copy(&item, Some(last), u64::MAX)
                    .unwrap()
                    .expect("a copy");
                test_support::edit_backup_copy(&self.store, &item, &last.record.name, |c| {
                    c.taken_unix -= 86_400;
                });
                // Else a project deleted today would leave its tenant's others none of the day's copies.
                test_support::copies_sent_a_day_earlier(&self.store);
                Value::Null
            }
            other => panic!("{other:?}"),
        }
    }
}
