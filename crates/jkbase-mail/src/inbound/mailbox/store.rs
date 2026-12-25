//! The mailbox spool's envelope store, which can be closed and opened again: after one I/O error (a
//! full disk is enough), at a read too, redb refuses every later write on that handle, and most reads.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use bytes::Bytes;
use jkbase_substrate::redb_control::RedbControlStore;
use jkbase_substrate::{ControlStore, Guard, Write};
use tokio::sync::RwLock;

use crate::inbound::spool::InboundSpoolError;

pub(super) const ENVELOPES: &str = "in";

pub(super) struct EnvelopeStore {
    path: PathBuf,
    /// `None` while it can't be opened.
    db: RwLock<Option<RedbControlStore>>,
    /// Something failed since the last open.
    failed: AtomicBool,
    #[cfg(test)]
    pub fault: std::sync::Mutex<Fault>,
}

/// What a disk error does to redb, for tests.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Default)]
pub(super) enum Fault {
    #[default]
    None,
    /// The next write fails, and isn't on disk.
    NextIsLost,
    /// The next write fails, and is on disk all the same.
    NextLands,
    /// Everything fails until it's opened again.
    Latched,
    /// So does opening it.
    DiskFull,
}

fn io(e: impl std::fmt::Display) -> InboundSpoolError {
    InboundSpoolError::Io(e.to_string())
}

impl EnvelopeStore {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        let db = RedbControlStore::open(&path)?;
        Ok(Self {
            path,
            db: RwLock::new(Some(db)),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            fault: Default::default(),
        })
    }

    pub fn failed(&self) -> bool {
        self.failed.load(SeqCst)
    }

    /// After a failure. An error leaves it closed, and `failed`.
    pub async fn reopen(&self) -> Result<(), InboundSpoolError> {
        let mut db = self.db.write().await;
        // Closed first, as one file can't be open twice.
        drop(db.take());
        #[cfg(test)]
        {
            let mut f = self.fault.lock().unwrap();
            if *f == Fault::DiskFull {
                return Err(io("no space left"));
            }
            *f = Fault::None;
        }
        let path = self.path.clone();
        let opened = tokio::task::spawn_blocking(move || RedbControlStore::open(path)).await;
        *db = Some(opened.map_err(io)?.map_err(io)?);
        self.failed.store(false, SeqCst);
        Ok(())
    }

    #[cfg(test)]
    fn latched(&self) -> bool {
        matches!(
            *self.fault.lock().unwrap(),
            Fault::Latched | Fault::DiskFull
        )
    }

    fn note<T>(&self, done: Result<T, InboundSpoolError>) -> Result<T, InboundSpoolError> {
        if done.is_err() {
            self.failed.store(true, SeqCst);
        }
        done
    }

    /// Every envelope with its id, in id order.
    pub async fn rows(&self) -> Result<Vec<(Bytes, Bytes)>, InboundSpoolError> {
        self.note(self.read_rows().await)
    }

    pub async fn get(&self, in_id: &str) -> Result<Option<Bytes>, InboundSpoolError> {
        self.note(self.read_row(in_id).await)
    }

    async fn read_rows(&self) -> Result<Vec<(Bytes, Bytes)>, InboundSpoolError> {
        #[cfg(test)]
        if self.latched() {
            return Err(io("previous I/O error"));
        }
        let db = self.db.read().await;
        let db = db.as_ref().ok_or_else(|| io("closed"))?;
        db.scan_prefix(ENVELOPES, b"").await.map_err(io)
    }

    async fn read_row(&self, in_id: &str) -> Result<Option<Bytes>, InboundSpoolError> {
        #[cfg(test)]
        if self.latched() {
            return Err(io("previous I/O error"));
        }
        let db = self.db.read().await;
        let db = db.as_ref().ok_or_else(|| io("closed"))?;
        db.get(ENVELOPES, in_id.as_bytes()).await.map_err(io)
    }

    /// An error says nothing of what is on disk: that is known once it's opened again.
    pub async fn transact(
        &self,
        guards: Vec<Guard>,
        write: Write,
    ) -> Result<(), InboundSpoolError> {
        self.note(self.write(guards, write).await)
    }

    async fn write(&self, guards: Vec<Guard>, write: Write) -> Result<(), InboundSpoolError> {
        #[cfg(test)]
        let fault = {
            let mut f = self.fault.lock().unwrap();
            let now = *f;
            if matches!(now, Fault::NextIsLost | Fault::NextLands) {
                *f = Fault::Latched;
            }
            now
        };
        #[cfg(test)]
        if !matches!(fault, Fault::None | Fault::NextLands) {
            return Err(io("no space left"));
        }
        let db = self.db.read().await;
        let db = db.as_ref().ok_or_else(|| io("closed"))?;
        db.transact(guards, vec![write]).await.map_err(io)?;
        #[cfg(test)]
        if fault == Fault::NextLands {
            return Err(io("no space left"));
        }
        Ok(())
    }
}
