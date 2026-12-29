//! Opening a project's store for strangers ([`super::public_files`]). It can take minutes: after a
//! crash, or an upgrade's restart, a large index is read from end to end. So the address's own
//! threads never do it, nor wait for it: they say that the store isn't open, and it is opened here,
//! on the runtime's blocking pool, once per project however many ask.
//!
//! **No turn is held for long.** [`AT_ONCE`] stores open at once, but one that takes longer than
//! [`LONG_AFTER`] gives its turn to the next and goes on as one of [`LONG_AT_ONCE`]. Only when that
//! many are full too do others wait: for that, over thirty projects must have indexes that take
//! long, all unopened. The project's own S3 requests need no turn.
//!
//! What it reads is not charged to the project's disk budget: it is no visitor's doing. It happens
//! once, as the store then stays open; one that fails isn't tried again for a while.

use super::ObjectStoreService;
use anyhow::{Context, Result};
use jkbase_proxy::files::Opening;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tracing::warn;

/// Together a small part of the blocking pool's 512 threads, which others need.
const AT_ONCE: usize = 8;
const LONG_AT_ONCE: usize = 32;
const LONG_AFTER: Duration = Duration::from_secs(2);

/// How long one that failed is left alone: nine times as long as it took, within these. A damaged
/// index may be read for minutes before it fails.
const RETRY_AFTER: (Duration, Duration) = (Duration::from_secs(30), Duration::from_secs(600));

pub(super) struct Opener {
    turns: Semaphore,
    long: Semaphore,
    /// By project: being opened, or failed a moment ago.
    under_way: Mutex<HashMap<String, Opening>>,
}

impl Default for Opener {
    fn default() -> Self {
        Self {
            turns: Semaphore::new(AT_ONCE),
            long: Semaphore::new(LONG_AT_ONCE),
            under_way: Mutex::default(),
        }
    }
}

impl Opener {
    fn under_way(&self) -> MutexGuard<'_, HashMap<String, Opening>> {
        self.under_way
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ObjectStoreService {
    /// Open `project`'s store, if there is one and nobody is at it already. It goes on when whoever
    /// asked goes away.
    pub(super) fn open_for_strangers(self: Arc<Self>, project: &str) -> Opening {
        let mut all = self.opener.under_way();
        // An error: its task is gone, by a panic.
        if let Some(opening) = all.get(project).filter(|o| o.has_changed().is_ok()) {
            return opening.clone();
        }
        let (tell, opening) = watch::channel(None);
        all.insert(project.to_string(), opening.clone());
        drop(all);
        let project = project.to_string();
        tokio::spawn(async move {
            let began = Instant::now();
            let opened = self.open_in_turn(&project).await;
            tell.send_replace(Some(opened.is_ok()));
            if let Err(e) = opened {
                let (least, most) = RETRY_AFTER;
                let wait = (began.elapsed() * 9).clamp(least, most);
                let error = format!("{e:#}");
                warn!(
                    project,
                    error,
                    ?wait,
                    "files address: a store can't be opened"
                );
                tokio::time::sleep(wait).await;
            }
            self.opener.under_way().remove(&project);
        });
        opening
    }

    pub(super) async fn open_in_turn(&self, project: &str) -> Result<()> {
        let turn = self.opener.turns.acquire().await?;
        // Held to the end, so that no delete removes the root meanwhile. Opening a store creates
        // its root, which a stranger's request must not.
        let Some(_gate) = self.gates.try_enter(project) else {
            return Ok(());
        };
        let root = self.data_dir.join("objectstore").join(project);
        if !tokio::fs::try_exists(&root).await? {
            return Ok(());
        }
        let opening = self.project_entry(project);
        tokio::pin!(opening);
        let opened = match tokio::time::timeout(LONG_AFTER, &mut opening).await {
            Ok(opened) => opened,
            Err(_) => tokio::select! {
                opened = &mut opening => opened,
                Ok(_long) = self.opener.long.acquire() => {
                    drop(turn);
                    opening.await
                }
            },
        };
        opened.map(drop).context("opening the store")
    }
}
