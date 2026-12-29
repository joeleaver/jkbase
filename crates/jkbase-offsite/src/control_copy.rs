//! The control store's own copies: a version of one fixed name in the nightly bucket, after
//! whatever it describes (P0-OFF-1), and in the hourly one.
//!
//! - **The hourly one** (`[hourly]` only) goes at most about hourly and only when its snapshot's
//!   bytes changed. It confirms no data key: a key is safe only once a copy that is kept 30 days
//!   holds it.
//! - **The snapshot isn't slowed.** It holds a read transaction on the live store, and while one is
//!   open every write there grows the file. It is read and written in one go, and the read limit is
//!   waited for right after, before anything else is read.

use super::config::SNAPSHOT_PREFIX;
use super::worker::{Scratch, Worker, now_unix};
use anyhow::{Context, Result};
use jkbase_control::store::{is_to_come, stamp_snapshot};
use jkbase_seal::ObjectId;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// The control store goes off-host at least this often, changed or not.
pub(crate) const CONTROL_STORE_EVERY_SECS: u64 = 24 * 60 * 60;
/// The hourly control store goes at most this often (the lane wakes every 15 minutes).
pub(super) const HOURLY_CONTROL_STORE_EVERY: Duration = Duration::from_secs(55 * 60);

impl Worker {
    /// Whether the nightly copy is due though nothing new asks for it.
    pub(super) fn control_store_due(&self) -> bool {
        match self.store.control_store_sent_unix() {
            Ok(Some(t)) => {
                let now = now_unix();
                self.control_copy_bad_since(t)
                    || self.store.control_copy_missing().unwrap_or(false)
                    || is_to_come(t, now)
                    || now.saturating_sub(t) >= CONTROL_STORE_EVERY_SECS
            }
            Ok(None) => true,
            Err(e) => {
                warn!(error = %e, "reading the control-store backup clock failed");
                true
            }
        }
    }

    /// Whether the keeper found a control-store copy bad since one was last `sent`.
    fn control_copy_bad_since(&self, sent: u64) -> bool {
        self.store.keeper_state().is_ok_and(|k| {
            k.control_bad_unix
                .is_some_and(|bad| bad > sent && !is_to_come(bad, now_unix()))
        })
    }

    /// A snapshot of the control store in the work dir, its reads waited for (module docs).
    async fn control_snapshot(&self) -> Result<Scratch> {
        let path = self.setup.work_dir.join(format!(
            "{SNAPSHOT_PREFIX}{}.redb",
            ObjectId::random().to_hex()
        ));
        // The thread's own until the file is there: it writes on when this future is dropped, and
        // may not even have begun then.
        let scratch = Scratch(path);
        let store = self.store.clone();
        let (scratch, len) = tokio::task::spawn_blocking(move || -> Result<_> {
            store.snapshot_to(&scratch.0)?;
            let len = std::fs::metadata(&scratch.0)?.len();
            Ok((scratch, len))
        })
        .await
        .context("snapshot task")??;
        self.setup.sender.read_limit().take(len).await;
        Ok(scratch)
    }

    /// Snapshot the control store and send it as a new version of its fixed name; then mark
    /// confirmed the data keys that were pending *before* the snapshot (a key minted during it
    /// stays pending until the next copy).
    pub(crate) async fn send_control_store(&self) -> Result<()> {
        let _one_lane = self.sending_control.lock().await;
        // What another lane sends from here on may miss the snapshot, and asks again.
        let was_dirty = self.dirty.replace(false);
        let sent = self.send_control_snapshot().await;
        if sent.is_err() && was_dirty {
            self.dirty.set(true);
        }
        sent
    }

    async fn send_control_snapshot(&self) -> Result<()> {
        let pending = self.store.pending_project_data_keys()?;
        let taken = now_unix();
        let scratch = self.control_snapshot().await?;
        stamp(&scratch, taken).await?;
        let put = self.setup.sender.send_control_store(&scratch.0).await?;
        drop(scratch);
        let confirmed = self.store.confirm_project_data_keys(&pending)?;
        self.store
            .record_control_store_sent(now_unix(), &put.version_id)?;
        info!(version = %put.version_id, size = put.size, keys_confirmed = confirmed,
            "control store copied off-host");
        Ok(())
    }

    /// Send the control store to the hourly bucket, if there is one whose lock is right, it is due,
    /// and its snapshot differs from the last one sent there (module docs).
    pub(crate) async fn send_hourly_control_store(&self) -> Result<()> {
        let hourly = self.setup.hourly.as_ref();
        let Some(hourly) = hourly.filter(|_| self.hourly_locked.get()) else {
            return Ok(());
        };
        let last = self.hourly_sent.get();
        if last.is_some_and(|(t, _)| t.elapsed() < HOURLY_CONTROL_STORE_EVERY) {
            return Ok(());
        }
        let taken = now_unix();
        let scratch = self.control_snapshot().await?;
        let path = scratch.0.clone();
        let (limit, _wanted) = hourly.read_limit().while_wanted();
        let hash = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
            let mut h = Sha256::new();
            std::io::copy(&mut limit.reader(std::fs::File::open(&path)?), &mut h)?;
            Ok(h.finalize().into())
        })
        .await
        .context("snapshot hash task")??;
        if last.is_some_and(|(_, h)| h == hash) {
            self.hourly_sent.set(Some((Instant::now(), hash)));
            return Ok(());
        }
        stamp(&scratch, taken).await?;
        let put = hourly.send_control_store(&scratch.0).await?;
        drop(scratch);
        self.hourly_sent.set(Some((Instant::now(), hash)));
        info!(version = %put.version_id, size = put.size, "control store copied to the hourly bucket");
        Ok(())
    }
}

/// Say in the snapshot itself when it was `taken`.
async fn stamp(snapshot: &Scratch, taken: u64) -> Result<()> {
    let path = snapshot.0.clone();
    tokio::task::spawn_blocking(move || stamp_snapshot(&path, taken))
        .await
        .context("snapshot stamp task")??;
    Ok(())
}
