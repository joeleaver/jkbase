//! The outbound spool (§4(d), D10): what makes `202` a promise (P0-MAIL-5).
//!
//! Envelopes live in the substrate's [`RedbControlStore`] (one ACID commit, fsync'd). Bodies are
//! plain files under `bodies/`, written to a temp name, fsync'd, renamed into place and the
//! directory fsync'd. The substrate's `LocalFsBlobStore` isn't used for bodies: it takes only a
//! source *path* (a second full write of every message) and doesn't fsync the directory after its
//! rename, so a crash could keep the envelope and lose the body's name — loss after `202`.
//!
//! Write order for an accept: body (durable) → envelope (durable) → only then `202`. A crash
//! between the two leaves a body with no envelope; [`Spool::open`] turns each into a pending
//! **release** (the body's file name is its send id), so the server gets its reservation back.
//! Removal runs the other way — envelope, then body — so a crash never leaves an envelope
//! pointing at nothing.
//!
//! The spool holds what the server authorized and nothing it didn't: the tenancy fields come from
//! the [`Authorization`], never the message.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use bytes::Bytes;
use jkbase_common::mail_edge::Authorization;
use jkbase_substrate::redb_control::RedbControlStore;
use jkbase_substrate::{ControlStore, Guard, SubstrateError, Write};
use serde::{Deserialize, Serialize};

use crate::spool_budget::{Over, SpoolBudget};

const ENVELOPES: &str = "env";
/// Send ids whose reservation must still be released (body orphaned by a crash, or a failed
/// accept whose immediate release didn't get through).
const RELEASES: &str = "rel";
const BODIES: &str = "bodies";
/// Longest send id we'll use as a file name. The server mints `snd_` + 32 hex.
const MAX_SEND_ID: usize = 64;

/// One spooled message's metadata. No subject, no body, no headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub send_id: String,
    pub project_id: String,
    pub provider_tenant: String,
    pub configuration_set: String,
    /// Our message id (`msg_…`), also in the `Message-ID` header.
    pub msg_id: String,
    /// The header From addr-spec (the provider's FromEmailAddress).
    pub from: String,
    /// Whose copy is still to be sent or reported, in the sender's spelling. One leaves the list
    /// once the server has recorded what became of their copy.
    pub recipients: Vec<String>,
    /// Body bytes, counted against the project's queued-bytes ceiling.
    pub size: u64,
    pub created_unix: u64,
    /// Temporary provider failures since it last took or refused a copy (drives the backoff).
    pub attempts: u32,
    pub next_attempt_unix: u64,
    /// What became of a copy (or of all that were left) that the server hasn't recorded yet. Only
    /// the report is retried, and nothing else is sent before it lands.
    #[serde(default)]
    pub pending: Option<Report>,
    /// A letter (`personal`): one submission for all its recipients, by the worker's own lane, and
    /// charged apart from the project's app mail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub letter: bool,
}

/// An authorized message to spool.
pub struct Outgoing<'a> {
    /// See [`Envelope::letter`].
    pub letter: bool,
    pub msg_id: &'a str,
    pub from: &'a str,
    pub recipients: &'a [String],
    pub body: Vec<u8>,
}

/// What every project's letters are charged to together. No project's name has a `|`.
const ALL_LETTERS: &str = "|letters";
/// Letters may fill this part of the host's spool, so that they never crowd out app mail...
const LETTERS_PART: u64 = 4;
/// ...and one project this part of that. Under a spool of 800 MiB, that is less than the largest
/// letter.
const LETTERS_SHARE: u64 = 8;

/// Whom `project_id`'s message counts against in the budget: the project, or for a letter the
/// project's letters and everybody's.
fn charged(project_id: &str, letter: bool) -> Vec<String> {
    match letter {
        false => vec![project_id.to_string()],
        true => vec![format!("{project_id}|letters"), ALL_LETTERS.into()],
    }
}

/// An outcome to report to the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "report", rename_all = "snake_case")]
pub enum Report {
    /// The provider accepted this recipient's copy.
    Submitted {
        recipient: String,
        provider_message_id: String,
    },
    /// The provider accepted a letter, for all of these at once.
    SubmittedLetter {
        recipients: Vec<String>,
        provider_message_id: String,
        /// What its writer called it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    /// The provider refused this recipient's copy for good, for this content-free reason.
    Refused { recipient: String, reason: String },
    /// No copy still waiting will ever go.
    Failed { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    /// Accepting would take the project past its queued-bytes ceiling.
    #[error("the project's mail queue is full")]
    OverCap,
    /// The host-wide spool ceiling (§4(b)): nobody's mail fits until some drains.
    #[error("the host's mail spool is full")]
    HostFull,
    #[error("spool write failed: {0}")]
    Io(String),
}

pub struct Spool {
    store: RedbControlStore,
    bodies: PathBuf,
    /// Bytes spooled per project and host-wide (shared with the inbound spool), the ceilings'
    /// ledger. Rebuilt from the envelopes at open; an accept reserves here *before* it writes, so
    /// two concurrent accepts can't both squeeze in.
    budget: Arc<SpoolBudget>,
}

/// A send id becomes a file name: allow only what the server mints.
fn valid_send_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SEND_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn sub(e: SubstrateError) -> SpoolError {
    SpoolError::Io(e.to_string())
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

impl Spool {
    /// Open (creating) the spool in `dir`, sweep crash leftovers, and rebuild the ledger.
    pub async fn open(dir: impl AsRef<Path>) -> anyhow::Result<Spool> {
        Self::open_with_budget(dir, SpoolBudget::unlimited()).await
    }

    /// [`Spool::open`], counting into a `budget` shared with the inbound spool.
    pub async fn open_with_budget(
        dir: impl AsRef<Path>,
        budget: Arc<SpoolBudget>,
    ) -> anyhow::Result<Spool> {
        let dir = dir.as_ref();
        let bodies = dir.join(BODIES);
        std::fs::create_dir_all(&bodies)
            .with_context(|| format!("creating {}", bodies.display()))?;
        let store = RedbControlStore::open(dir.join("envelopes.redb"))
            .context("opening the spool's envelope store")?;
        let spool = Spool {
            store,
            bodies,
            budget,
        };
        for e in spool.all().await? {
            let names = charged(&e.project_id, e.letter);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            spool.budget.restore(e.size, e.size, &names);
        }
        spool.sweep().await?;
        Ok(spool)
    }

    /// Temp files are half-written bodies (never answered `202`): delete. A body with no envelope
    /// was never answered `202` either: its reservation goes back (a durable pending release),
    /// then the body goes.
    async fn sweep(&self) -> anyhow::Result<()> {
        // Keyed on the raw rows, not the decoded envelopes: a row we can't read still owns its
        // body (it's left in place for an operator, never released and deleted).
        let rows = self.store.scan_prefix(ENVELOPES, b"").await?;
        let live: std::collections::HashSet<String> = rows
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        for entry in std::fs::read_dir(&self.bodies)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if valid_send_id(&name) && live.contains(name.as_ref() as &str) {
                continue;
            }
            if valid_send_id(&name) {
                self.add_release(&name).await?;
                tracing::warn!(send_id = %name, "spool: body without envelope; releasing");
            }
            std::fs::remove_file(entry.path())?;
        }
        fsync_dir(&self.bodies)?;
        Ok(())
    }

    fn body_path(&self, send_id: &str) -> PathBuf {
        self.bodies.join(send_id)
    }

    /// Spool one authorized message (P0-MAIL-5). `Ok` = durable: the caller may answer `202`.
    /// On `Err` nothing is left behind and the caller must release the reservation.
    pub async fn accept(
        &self,
        auth: &Authorization,
        msg: Outgoing<'_>,
        now: u64,
    ) -> Result<(), SpoolError> {
        let Outgoing {
            letter,
            msg_id,
            from,
            recipients,
            body,
        } = msg;
        if !valid_send_id(&auth.send_id) {
            return Err(SpoolError::Io("server minted an unusable send id".into()));
        }
        let size = body.len() as u64;
        let names = charged(&auth.project_id, letter);
        let wanted: Vec<(&str, u64)> = match names.as_slice() {
            [mine, all] => {
                let most = self.budget.host_max() / LETTERS_PART;
                let share = auth.queued_bytes_max.min(most / LETTERS_SHARE);
                vec![(mine, share), (all, most)]
            }
            _ => vec![(&auth.project_id, auth.queued_bytes_max)],
        };
        match self.budget.reserve(size, size, &wanted) {
            Ok(()) => {}
            Err(Over::Project(name)) if name == ALL_LETTERS => return Err(SpoolError::HostFull),
            Err(Over::Host) => return Err(SpoolError::HostFull),
            Err(Over::Project(_)) => return Err(SpoolError::OverCap),
        }
        let env = Envelope {
            send_id: auth.send_id.clone(),
            project_id: auth.project_id.clone(),
            provider_tenant: auth.provider_tenant.clone(),
            configuration_set: auth.configuration_set.clone(),
            msg_id: msg_id.into(),
            from: from.into(),
            recipients: recipients.to_vec(),
            size,
            created_unix: now,
            attempts: 0,
            next_attempt_unix: now,
            pending: None,
            letter,
        };
        let res = self.write_new(&env, body).await;
        if res.is_err() {
            self.unreserve(&env);
        }
        res
    }

    async fn write_new(&self, env: &Envelope, body: Vec<u8>) -> Result<(), SpoolError> {
        let path = self.body_path(&env.send_id);
        let dir = self.bodies.clone();
        let tmp = dir.join(format!(".tmp-{}", env.send_id));
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let r = (|| {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?;
                f.write_all(&body)?;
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
        .map_err(|e| SpoolError::Io(e.to_string()))?;
        written.map_err(|e| SpoolError::Io(e.to_string()))?;
        let put = self
            .store
            .transact(
                vec![Guard::Absent {
                    table: ENVELOPES.into(),
                    key: Bytes::from(env.send_id.clone()),
                }],
                vec![Write::Put {
                    table: ENVELOPES.into(),
                    key: Bytes::from(env.send_id.clone()),
                    value: Bytes::from(serde_json::to_vec(env).expect("envelope serializes")),
                }],
            )
            .await;
        if let Err(e) = put {
            // The body is unreferenced: take it back so the sweep doesn't release twice.
            let _ = self.remove_body(&env.send_id).await;
            return Err(sub(e));
        }
        Ok(())
    }

    fn unreserve(&self, env: &Envelope) {
        let names = charged(&env.project_id, env.letter);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        self.budget.release(env.size, env.size, &names);
    }

    /// Bytes spooled for `project_id` (outbound and inbound: the ledger is shared).
    pub fn queued_bytes(&self, project_id: &str) -> u64 {
        self.budget.project(project_id)
    }

    /// Every envelope, in send-id order.
    pub async fn all(&self) -> Result<Vec<Envelope>, SpoolError> {
        let rows = self.store.scan_prefix(ENVELOPES, b"").await.map_err(sub)?;
        let mut out = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            match serde_json::from_slice(&v) {
                Ok(e) => out.push(e),
                // Never silently drop mail: an unreadable row stays put and is shouted about.
                Err(e) => tracing::error!(key = %String::from_utf8_lossy(&k), error = %e,
                    "spool: unreadable envelope left in place"),
            }
        }
        Ok(out)
    }

    /// Envelopes whose next attempt is due at `now`.
    pub async fn due(&self, now: u64) -> Result<Vec<Envelope>, SpoolError> {
        let mut v = self.all().await?;
        v.retain(|e| e.next_attempt_unix <= now);
        Ok(v)
    }

    /// Overwrite an existing envelope (attempts, schedule, a pending report).
    pub async fn update(&self, env: &Envelope) -> Result<(), SpoolError> {
        let key = Bytes::from(env.send_id.clone());
        self.store
            .transact(
                vec![Guard::Present {
                    table: ENVELOPES.into(),
                    key: key.clone(),
                }],
                vec![Write::Put {
                    table: ENVELOPES.into(),
                    key,
                    value: Bytes::from(serde_json::to_vec(env).expect("envelope serializes")),
                }],
            )
            .await
            .map_err(sub)
    }

    pub async fn read_body(&self, send_id: &str) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(self.body_path(send_id)).await
    }

    /// Settled: drop the envelope, then the body.
    pub async fn remove(&self, env: &Envelope) -> Result<(), SpoolError> {
        self.store
            .transact(
                vec![],
                vec![Write::Delete {
                    table: ENVELOPES.into(),
                    key: Bytes::from(env.send_id.clone()),
                }],
            )
            .await
            .map_err(sub)?;
        self.unreserve(env);
        self.remove_body(&env.send_id).await
    }

    async fn remove_body(&self, send_id: &str) -> Result<(), SpoolError> {
        match tokio::fs::remove_file(self.body_path(send_id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SpoolError::Io(e.to_string())),
        }
    }

    /// Remember that `send_id`'s reservation must go back.
    pub async fn add_release(&self, send_id: &str) -> Result<(), SpoolError> {
        self.store
            .transact(
                vec![],
                vec![Write::Put {
                    table: RELEASES.into(),
                    key: Bytes::from(send_id.to_owned()),
                    value: Bytes::new(),
                }],
            )
            .await
            .map_err(sub)
    }

    pub async fn pending_releases(&self) -> Result<Vec<String>, SpoolError> {
        let rows = self.store.scan_prefix(RELEASES, b"").await.map_err(sub)?;
        Ok(rows
            .into_iter()
            .map(|(k, _)| String::from_utf8_lossy(&k).into_owned())
            .collect())
    }

    pub async fn clear_release(&self, send_id: &str) -> Result<(), SpoolError> {
        self.store
            .transact(
                vec![],
                vec![Write::Delete {
                    table: RELEASES.into(),
                    key: Bytes::from(send_id.to_owned()),
                }],
            )
            .await
            .map_err(sub)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(send_id: &str, max: u64) -> Authorization {
        Authorization {
            send_id: send_id.into(),
            tenant_id: "t1".into(),
            project_id: "p1".into(),
            provider_tenant: "prj-x-tx".into(),
            configuration_set: "prj-x-tx".into(),
            queued_bytes_max: max,
            unsubscribe: None,
        }
    }

    async fn put(s: &Spool, id: &str, max: u64, body: &[u8]) -> Result<(), SpoolError> {
        put_as(s, "p1", false, id, max, body).await
    }

    async fn put_as(
        s: &Spool,
        project: &str,
        letter: bool,
        id: &str,
        max: u64,
        body: &[u8],
    ) -> Result<(), SpoolError> {
        let to = vec!["a@b.example".to_string()];
        s.accept(
            &Authorization {
                project_id: project.into(),
                ..auth(id, max)
            },
            Outgoing {
                letter,
                msg_id: "msg_1",
                from: "x@y.example",
                recipients: &to,
                body: body.to_vec(),
            },
            100,
        )
        .await
    }

    #[tokio::test]
    async fn survives_reopen_and_keeps_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = Spool::open(dir.path()).await.unwrap();
            put(&s, "snd_a", 1000, b"hello").await.unwrap();
            assert_eq!(s.queued_bytes("p1"), 5);
        }
        let s = Spool::open(dir.path()).await.unwrap();
        let all = s.all().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].provider_tenant, "prj-x-tx");
        assert_eq!(s.read_body("snd_a").await.unwrap(), b"hello");
        assert_eq!(s.queued_bytes("p1"), 5);
        s.remove(&all[0]).await.unwrap();
        assert_eq!(s.queued_bytes("p1"), 0);
        assert!(s.read_body("snd_a").await.is_err());
        assert!(s.pending_releases().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cap_is_per_project_and_counts_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let s = Spool::open(dir.path()).await.unwrap();
        put(&s, "snd_a", 10, b"123456").await.unwrap();
        assert!(matches!(
            put(&s, "snd_b", 10, b"12345").await,
            Err(SpoolError::OverCap)
        ));
        // Nothing of the refused one is on disk or in the ledger.
        assert!(s.read_body("snd_b").await.is_err());
        assert_eq!(s.queued_bytes("p1"), 6);
        put(&s, "snd_c", 10, b"1234").await.unwrap();
    }

    /// Neither a project's own app mail nor anybody else's loses room to letters, and one project's
    /// letters leave room for another's; the same after a restart.
    #[tokio::test]
    async fn letters_have_a_room_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        // Letters: 100 in all, 12 for one project.
        let open = || Spool::open_with_budget(dir.path(), SpoolBudget::new(400));
        let over = |r| matches!(r, Err(SpoolError::OverCap));
        let mut s = open().await.unwrap();
        put_as(&s, "p1", true, "snd_a", 50, &[0; 12]).await.unwrap();
        for _ in 0..2 {
            assert!(over(put_as(&s, "p1", true, "snd_b", 50, b"x").await));
            assert_eq!(s.queued_bytes("p1"), 0, "the app's own is untouched");
            put_as(&s, "p1", false, "snd_c", 50, &[0; 50])
                .await
                .unwrap();
            assert!(over(put_as(&s, "p1", false, "snd_d", 50, b"x").await));
            for e in s.all().await.unwrap().iter().filter(|e| !e.letter) {
                s.remove(e).await.unwrap();
            }
            // Its own ceiling still counts where that is lower.
            assert!(over(put_as(&s, "p2", true, "snd_e", 5, &[0; 6]).await));
            drop(s);
            s = open().await.unwrap();
        }
        for i in 2..=8 {
            let (p, id) = (format!("p{i}"), format!("snd_{i}"));
            put_as(&s, &p, true, &id, 50, &[0; 12]).await.unwrap();
        }
        let full = put_as(&s, "p9", true, "snd_9", 50, &[0; 12]).await;
        assert!(matches!(full, Err(SpoolError::HostFull)), "{full:?}");
        put_as(&s, "p9", false, "snd_9", 300, &[0; 300])
            .await
            .unwrap();
        for e in s.all().await.unwrap() {
            s.remove(&e).await.unwrap();
        }
        put_as(&s, "p1", true, "snd_a", 50, &[0; 12]).await.unwrap();
    }

    /// An app's envelope is on disk what it was before letters, and one from then is read as an
    /// app's.
    #[tokio::test]
    async fn an_apps_envelope_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let s = Spool::open(dir.path()).await.unwrap();
        put(&s, "snd_a", 10, b"x").await.unwrap();
        put_as(&s, "p1", true, "snd_b", 10, b"x").await.unwrap();
        let all = s.all().await.unwrap();
        let app = serde_json::to_string(&all[0]).unwrap();
        assert!(!app.contains("letter"), "{app}");
        assert!(!serde_json::from_str::<Envelope>(&app).unwrap().letter);
        assert!(all[1].letter);
    }

    #[tokio::test]
    async fn orphan_body_becomes_a_pending_release() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = Spool::open(dir.path()).await.unwrap();
            put(&s, "snd_a", 1000, b"kept").await.unwrap();
        }
        // A crash between the body and the envelope, and a half-written temp.
        std::fs::write(dir.path().join(BODIES).join("snd_orphan"), b"x").unwrap();
        std::fs::write(dir.path().join(BODIES).join(".tmp-snd_z"), b"x").unwrap();
        let s = Spool::open(dir.path()).await.unwrap();
        assert_eq!(s.pending_releases().await.unwrap(), vec!["snd_orphan"]);
        let names: Vec<_> = std::fs::read_dir(dir.path().join(BODIES))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["snd_a"]);
        s.clear_release("snd_orphan").await.unwrap();
        assert!(s.pending_releases().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unreadable_envelope_keeps_its_body() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = Spool::open(dir.path()).await.unwrap();
            put(&s, "snd_a", 1000, b"kept").await.unwrap();
            s.store
                .transact(
                    vec![],
                    vec![Write::Put {
                        table: ENVELOPES.into(),
                        key: Bytes::from_static(b"snd_a"),
                        value: Bytes::from_static(b"not json"),
                    }],
                )
                .await
                .unwrap();
        }
        let s = Spool::open(dir.path()).await.unwrap();
        assert!(s.all().await.unwrap().is_empty());
        assert!(s.pending_releases().await.unwrap().is_empty());
        assert_eq!(s.read_body("snd_a").await.unwrap(), b"kept");
    }

    #[tokio::test]
    async fn refuses_a_send_id_that_isnt_a_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let s = Spool::open(dir.path()).await.unwrap();
        for bad in ["../x", "", "a/b", ".tmp"] {
            assert!(matches!(
                put(&s, bad, 1000, b"x").await,
                Err(SpoolError::Io(_))
            ));
        }
        assert_eq!(s.queued_bytes("p1"), 0);
    }

    #[tokio::test]
    async fn due_respects_the_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let s = Spool::open(dir.path()).await.unwrap();
        put(&s, "snd_a", 1000, b"x").await.unwrap();
        let mut e = s.all().await.unwrap().remove(0);
        e.next_attempt_unix = 500;
        s.update(&e).await.unwrap();
        assert!(s.due(499).await.unwrap().is_empty());
        assert_eq!(s.due(500).await.unwrap().len(), 1);
    }
}
