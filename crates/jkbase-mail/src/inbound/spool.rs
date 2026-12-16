//! The inbound spool: what makes `250` a promise (P0-MAIL-5).
//!
//! One message is one body file (`bodies/{in_id}`) and one envelope row; the envelope lists a
//! **copy** per accepted recipient, each delivered and retried on its own. The body is shared, so
//! the host-wide ceiling pays for it once, while each recipient project's ceiling pays its full
//! size for as long as that project has a copy waiting ([`SpoolBudget`]).
//!
//! Write order for an accept is the outbound spool's: body to a temp name → fsync → rename →
//! fsync the directory → envelope in one durable redb commit → only then `250`. A crash before
//! the envelope leaves a body with no envelope, which was never answered `250`: [`InboundSpool::open`]
//! deletes it. Removal runs the other way (envelope, then body).

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use bytes::Bytes;
use jkbase_substrate::redb_control::RedbControlStore;
use jkbase_substrate::{ControlStore, Guard, SubstrateError, Write};
use serde::{Deserialize, Serialize};

use crate::spool_budget::{Over, SpoolBudget};

const ENVELOPES: &str = "in";
const BODIES: &str = "bodies";
/// `in_` + hex, as [`new_in_id`] mints and the server's ledger checks.
const MAX_IN_ID: usize = 64;

/// One recipient's copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copy {
    pub project_id: String,
    /// The project's owner when RCPT accepted it: the dispatcher's fairness key, nothing more.
    /// `""` in a row from before it was recorded (the project then stands alone).
    #[serde(default)]
    pub tenant: String,
    /// As received in RCPT TO.
    pub recipient: String,
    pub attempts: u32,
    pub next_attempt_unix: u64,
}

/// One spooled message's metadata. No subject, no body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundEnvelope {
    pub in_id: String,
    /// `""` for the null reverse-path.
    pub envelope_from: String,
    pub remote_ip: String,
    pub received_unix: u64,
    /// The `Authentication-Results` value we prepended, one line.
    pub auth_results: String,
    pub size: u64,
    pub sha256: String,
    /// The server has the ledger rows (metering, the daily count): copies may be delivered.
    pub reported: bool,
    pub copies: Vec<Copy>,
}

impl InboundEnvelope {
    fn projects(&self) -> BTreeSet<&str> {
        self.copies.iter().map(|c| c.project_id.as_str()).collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InboundSpoolError {
    #[error("the host's mail spool is full")]
    HostFull,
    #[error("project {0}'s mail queue is full")]
    ProjectFull(String),
    #[error("spool write failed: {0}")]
    Io(String),
}

/// A fresh message id: `in_` + 32 hex.
pub fn new_in_id() -> String {
    format!("in_{}", crate::random_hex(16))
}

fn valid_in_id(id: &str) -> bool {
    id.len() <= MAX_IN_ID
        && id
            .strip_prefix("in_")
            .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn sub(e: SubstrateError) -> InboundSpoolError {
    InboundSpoolError::Io(e.to_string())
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

pub struct InboundSpool {
    store: RedbControlStore,
    bodies: PathBuf,
    budget: Arc<SpoolBudget>,
    /// Envelope changes are read-modify-write of the stored row under this lock, so copies of
    /// one message settled at the same time can't write each other's state back.
    writes: tokio::sync::Mutex<()>,
}

impl InboundSpool {
    /// Open (creating) the spool in `dir`, delete bodies no envelope names, and count what's
    /// spooled into `budget`.
    pub async fn open(dir: impl AsRef<Path>, budget: Arc<SpoolBudget>) -> anyhow::Result<Self> {
        let dir = dir.as_ref();
        let bodies = dir.join(BODIES);
        std::fs::create_dir_all(&bodies)
            .with_context(|| format!("creating {}", bodies.display()))?;
        let store = RedbControlStore::open(dir.join("inbound.redb"))
            .context("opening the inbound spool's envelope store")?;
        let spool = InboundSpool {
            store,
            bodies,
            budget,
            writes: tokio::sync::Mutex::new(()),
        };
        let rows = spool.store.scan_prefix(ENVELOPES, b"").await?;
        let live: BTreeSet<String> = rows
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        for e in spool.all().await? {
            let projects: Vec<&str> = e.projects().into_iter().collect();
            spool.budget.restore(e.size, e.size, &projects);
        }
        for entry in std::fs::read_dir(&spool.bodies)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_in_id(&name) && live.contains(&name) {
                continue;
            }
            // A temp file, or a body whose envelope never committed: never answered `250`.
            tracing::warn!(file = %name, "inbound spool: removing a body without envelope");
            std::fs::remove_file(entry.path())?;
        }
        fsync_dir(&spool.bodies)?;
        Ok(spool)
    }

    fn body_path(&self, in_id: &str) -> PathBuf {
        self.bodies.join(in_id)
    }

    /// Spool one message. `projects` names each recipient project with its queued-bytes ceiling.
    /// `Ok` = durable: the caller may answer `250`. On `Err` nothing is left behind.
    pub async fn accept(
        &self,
        env: InboundEnvelope,
        projects: &[(&str, u64)],
        message: Vec<u8>,
    ) -> Result<(), InboundSpoolError> {
        if !valid_in_id(&env.in_id) {
            return Err(InboundSpoolError::Io("unusable message id".into()));
        }
        let size = env.size;
        match self.budget.reserve(size, size, projects) {
            Ok(()) => {}
            Err(Over::Host) => return Err(InboundSpoolError::HostFull),
            Err(Over::Project(p)) => return Err(InboundSpoolError::ProjectFull(p)),
        }
        let res = self.write_new(&env, message).await;
        if res.is_err() {
            let names: Vec<&str> = projects.iter().map(|(p, _)| *p).collect();
            self.budget.release(size, size, &names);
        }
        res
    }

    async fn write_new(
        &self,
        env: &InboundEnvelope,
        message: Vec<u8>,
    ) -> Result<(), InboundSpoolError> {
        let path = self.body_path(&env.in_id);
        let dir = self.bodies.clone();
        let tmp = dir.join(format!(".tmp-{}", env.in_id));
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let r = (|| {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?;
                f.write_all(&message)?;
                f.sync_all()?;
                std::fs::rename(&tmp, &path)?;
                fsync_dir(&dir)
            })();
            if r.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            r
        })
        .await
        .map_err(|e| InboundSpoolError::Io(e.to_string()))?;
        written.map_err(|e| InboundSpoolError::Io(e.to_string()))?;
        let put = self
            .store
            .transact(
                vec![Guard::Absent {
                    table: ENVELOPES.into(),
                    key: Bytes::from(env.in_id.clone()),
                }],
                vec![put(env)],
            )
            .await;
        if let Err(e) = put {
            let _ = self.remove_body(&env.in_id).await;
            return Err(sub(e));
        }
        Ok(())
    }

    /// Every envelope, in id order. An unreadable row is left in place and logged, never dropped.
    pub async fn all(&self) -> Result<Vec<InboundEnvelope>, InboundSpoolError> {
        let rows = self.store.scan_prefix(ENVELOPES, b"").await.map_err(sub)?;
        let mut out = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            match serde_json::from_slice(&v) {
                Ok(e) => out.push(e),
                Err(e) => tracing::error!(key = %String::from_utf8_lossy(&k), error = %e,
                    "inbound spool: unreadable envelope left in place"),
            }
        }
        Ok(out)
    }

    pub async fn read_body(&self, in_id: &str) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(self.body_path(in_id)).await
    }

    /// The envelope as stored now.
    pub async fn get(&self, in_id: &str) -> Result<Option<InboundEnvelope>, InboundSpoolError> {
        let Some(v) = self
            .store
            .get(ENVELOPES, in_id.as_bytes())
            .await
            .map_err(sub)?
        else {
            return Ok(None);
        };
        serde_json::from_slice(&v)
            .map(Some)
            .map_err(|e| InboundSpoolError::Io(format!("unreadable envelope: {e}")))
    }

    /// Overwrite an existing envelope as given (tests and tools; the dispatcher changes one
    /// field at a time with the methods below).
    pub async fn update(&self, env: &InboundEnvelope) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        self.put_existing(env).await
    }

    async fn put_existing(&self, env: &InboundEnvelope) -> Result<(), InboundSpoolError> {
        self.store
            .transact(
                vec![Guard::Present {
                    table: ENVELOPES.into(),
                    key: Bytes::from(env.in_id.clone()),
                }],
                vec![put(env)],
            )
            .await
            .map_err(sub)
    }

    /// The server has the message.
    pub async fn mark_reported(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        let Some(mut env) = self.get(in_id).await? else {
            return Ok(());
        };
        env.reported = true;
        self.put_existing(&env).await
    }

    /// One more failed try for a copy: next due at `at`.
    pub async fn reschedule_copy(
        &self,
        in_id: &str,
        project_id: &str,
        recipient: &str,
        at: u64,
    ) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        let Some(mut env) = self.get(in_id).await? else {
            return Ok(());
        };
        let Some(c) = env
            .copies
            .iter_mut()
            .find(|c| c.project_id == project_id && c.recipient == recipient)
        else {
            return Ok(());
        };
        c.attempts = c.attempts.saturating_add(1);
        c.next_attempt_unix = at;
        self.put_existing(&env).await
    }

    /// One copy is settled (delivered, failed for good, or dropped): remove it, give its project
    /// its bytes back if it has no other copy, and remove the message once no copy is left.
    pub async fn finish_copy(
        &self,
        in_id: &str,
        project_id: &str,
        recipient: &str,
    ) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        let Some(env) = self.get(in_id).await? else {
            return Ok(());
        };
        let mut next = env.clone();
        next.copies
            .retain(|c| !(c.project_id == project_id && c.recipient == recipient));
        if next.copies.len() == env.copies.len() {
            return Ok(());
        }
        let project_done = !next.copies.iter().any(|c| c.project_id == project_id);
        if next.copies.is_empty() {
            self.delete_row(in_id).await?;
            self.budget.release(env.size, env.size, &[project_id]);
            return self.remove_body(in_id).await;
        }
        self.put_existing(&next).await?;
        if project_done {
            self.budget.release(0, env.size, &[project_id]);
        }
        Ok(())
    }

    /// Drop the whole message: every copy at once.
    pub async fn drop_message(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        let _w = self.writes.lock().await;
        let Some(env) = self.get(in_id).await? else {
            return Ok(());
        };
        self.delete_row(in_id).await?;
        let projects: Vec<&str> = env.projects().into_iter().collect();
        self.budget.release(env.size, env.size, &projects);
        self.remove_body(in_id).await
    }

    async fn delete_row(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        self.store
            .transact(
                vec![],
                vec![Write::Delete {
                    table: ENVELOPES.into(),
                    key: Bytes::from(in_id.to_string()),
                }],
            )
            .await
            .map_err(sub)
    }

    async fn remove_body(&self, in_id: &str) -> Result<(), InboundSpoolError> {
        match tokio::fs::remove_file(self.body_path(in_id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(InboundSpoolError::Io(e.to_string())),
        }
    }
}

fn put(env: &InboundEnvelope) -> Write {
    Write::Put {
        table: ENVELOPES.into(),
        key: Bytes::from(env.in_id.clone()),
        value: Bytes::from(serde_json::to_vec(env).expect("envelope serializes")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(id: &str, copies: &[(&str, &str)], size: u64) -> InboundEnvelope {
        InboundEnvelope {
            in_id: id.into(),
            envelope_from: "a@b.example".into(),
            remote_ip: "192.0.2.1".into(),
            received_unix: 1,
            auth_results: "mx.example; none".into(),
            size,
            sha256: "00".into(),
            reported: false,
            copies: copies
                .iter()
                .map(|(p, r)| Copy {
                    project_id: (*p).into(),
                    tenant: String::new(),
                    recipient: (*r).into(),
                    attempts: 0,
                    next_attempt_unix: 1,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn accept_is_durable_and_copies_settle_one_by_one() {
        let dir = tempfile::tempdir().unwrap();
        let budget = SpoolBudget::new(1000);
        let s = InboundSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        let e = env("in_0a", &[("p1", "a@x"), ("p1", "b@x"), ("p2", "c@y")], 10);
        s.accept(e.clone(), &[("p1", 100), ("p2", 100)], vec![b'm'; 10])
            .await
            .unwrap();
        assert_eq!(
            (budget.total(), budget.project("p1"), budget.project("p2")),
            (10, 10, 10)
        );
        assert_eq!(s.read_body("in_0a").await.unwrap(), vec![b'm'; 10]);

        // Reopen: the ledger is rebuilt from the envelope.
        drop(s);
        let budget = SpoolBudget::new(1000);
        let s = InboundSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        assert_eq!(s.all().await.unwrap(), vec![e.clone()]);
        assert_eq!((budget.total(), budget.project("p1")), (10, 10));

        s.finish_copy("in_0a", "p1", "a@x").await.unwrap();
        assert_eq!(budget.project("p1"), 10, "p1 still has b@x waiting");
        s.finish_copy("in_0a", "p1", "a@x").await.unwrap();
        assert_eq!(budget.project("p1"), 10, "settling twice changes nothing");
        s.reschedule_copy("in_0a", "p2", "c@y", 99).await.unwrap();
        s.finish_copy("in_0a", "p1", "b@x").await.unwrap();
        assert_eq!((budget.total(), budget.project("p1")), (10, 0));
        let left = s.get("in_0a").await.unwrap().unwrap();
        assert_eq!(left.copies.len(), 1);
        assert_eq!(
            (left.copies[0].attempts, left.copies[0].next_attempt_unix),
            (1, 99)
        );
        s.finish_copy("in_0a", "p2", "c@y").await.unwrap();
        assert_eq!((budget.total(), budget.project("p2")), (0, 0));
        assert!(s.all().await.unwrap().is_empty());
        assert!(s.read_body("in_0a").await.is_err());
    }

    #[tokio::test]
    async fn ceilings_refuse_and_leave_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let budget = SpoolBudget::new(15);
        let s = InboundSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        s.accept(
            env("in_01", &[("p1", "a@x")], 10),
            &[("p1", 100)],
            vec![0; 10],
        )
        .await
        .unwrap();
        let r = s
            .accept(
                env("in_02", &[("p2", "a@y")], 10),
                &[("p2", 100)],
                vec![0; 10],
            )
            .await;
        assert!(matches!(r, Err(InboundSpoolError::HostFull)));
        let r = s
            .accept(env("in_03", &[("p1", "a@x")], 5), &[("p1", 12)], vec![0; 5])
            .await;
        assert!(matches!(r, Err(InboundSpoolError::ProjectFull(p)) if p == "p1"));
        assert_eq!(s.all().await.unwrap().len(), 1);
        assert_eq!(budget.total(), 10);
    }

    #[tokio::test]
    async fn orphan_bodies_are_removed_at_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(BODIES)).unwrap();
        std::fs::write(dir.path().join(BODIES).join("in_ff"), b"x").unwrap();
        std::fs::write(dir.path().join(BODIES).join(".tmp-in_fe"), b"x").unwrap();
        let s = InboundSpool::open(dir.path(), SpoolBudget::unlimited())
            .await
            .unwrap();
        assert!(s.read_body("in_ff").await.is_err());
        assert_eq!(
            std::fs::read_dir(dir.path().join(BODIES)).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn drop_message_releases_every_project() {
        let dir = tempfile::tempdir().unwrap();
        let budget = SpoolBudget::unlimited();
        let s = InboundSpool::open(dir.path(), budget.clone())
            .await
            .unwrap();
        let e = env("in_0b", &[("p1", "a@x"), ("p2", "b@y")], 7);
        s.accept(e.clone(), &[("p1", 100), ("p2", 100)], vec![0; 7])
            .await
            .unwrap();
        s.drop_message(&e.in_id).await.unwrap();
        assert_eq!(
            (budget.total(), budget.project("p1"), budget.project("p2")),
            (0, 0, 0)
        );
        assert!(s.all().await.unwrap().is_empty());
    }
}
