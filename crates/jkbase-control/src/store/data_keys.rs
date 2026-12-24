//! Per-project data keys for everything sent off the host (backups now, the slow tier next).
//! Design: `docs/cold-storage-tier-design.md`, "Encryption and keys".
//!
//! A key is stored only **wrapped twice** ([`jkbase_seal::wrap`]): under the host key file
//! (daily use) and to the offline recovery key (survives losing the host). Both wrappings are
//! bound to `(project_id, project generation, key_id)`, so a row copied onto another project,
//! or onto a later project that reuses the slug, fails to unwrap.
//!
//! **Every call names the incarnation** (P0-KEY-2). A caller passes the project generation of
//! the data it is about to seal; a key is handed out only while the project is registered
//! under that generation and the key row belongs to it. The caller must read the generation
//! **before** taking the data (a snapshot, a tar) and pass that value — never one read after:
//! snapshot A, A deleted, B registers the slug, a late read yields B's generation and would
//! seal A's data under B's key. Read before, and the store refuses instead.
//!
//! **No key is used before it is safe** (P0-KEY-1). A new key is [`DataKeyState::Pending`]
//! until a control-store backup that holds its row is confirmed in every off-host copy; only
//! then is it [`DataKeyState::Confirmed`] and handed out. Otherwise a host that died an hour
//! after minting a key would leave remote copies nobody can decrypt. The backup job records
//! which keys a backup held with [`Store::pending_project_data_keys`] *before* taking it, and
//! calls [`Store::confirm_project_data_keys`] with that list once the copy is confirmed — so
//! a key minted during the backup stays pending until the next one.

use super::*;
use base64::engine::general_purpose::STANDARD as B64;
use jkbase_seal::wrap::{self, KeyContext};
use jkbase_seal::{DataKey, DataKeyId, HostKey, Identity, Recipient};

/// One project's data key at rest. Only wrapped forms are stored; neither unwraps without a
/// key the store doesn't hold.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredDataKey {
    /// Hex [`DataKeyId`]: which key this is. Part of both wrappings' context.
    pub key_id: String,
    /// The project's generation ([`Project::generation`]) when the key was minted: the key
    /// belongs to that incarnation only. Part of both wrappings' context.
    pub project_generation: String,
    /// base64 of `wrap::for_host`.
    pub host_wrapped: String,
    /// base64 of `wrap::for_recovery` (an age envelope to the recovery key).
    pub recovery_wrapped: String,
    pub created_unix: u64,
    /// When a control-store backup holding this row was confirmed off-host. `None` = pending:
    /// the key must not encrypt anything sent away yet.
    pub confirmed_unix: Option<u64>,
}

/// What [`Store::project_data_key`] found.
pub enum DataKeyState {
    /// The project has no data key yet ([`Store::ensure_project_data_key`] makes one).
    Missing,
    /// Minted, but not yet in a confirmed off-host control-store backup. Don't encrypt with it.
    Pending { key_id: DataKeyId },
    /// Safe to encrypt with: a copy of it survives the host.
    Confirmed { key_id: DataKeyId, key: DataKey },
}

impl DataKeyState {
    /// The key, only if it may encrypt something sent off-host.
    pub fn confirmed(self) -> Option<(DataKeyId, DataKey)> {
        match self {
            Self::Confirmed { key_id, key } => Some((key_id, key)),
            _ => None,
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn decode_row(project_id: &str, bytes: &[u8]) -> Result<(StoredDataKey, DataKeyId)> {
    let row: StoredDataKey = serde_json::from_slice(bytes)
        .with_context(|| format!("data key row for {project_id} is corrupt"))?;
    let id = DataKeyId::from_hex(&row.key_id)
        .with_context(|| format!("data key row for {project_id} has a bad key id"))?;
    Ok((row, id))
}

/// That `bytes` is a data key's row, both wrappings legible. Opens neither.
pub(super) fn parses(bytes: &[u8]) -> Result<()> {
    let (row, _) = decode_row("", bytes)?;
    for w in [&row.host_wrapped, &row.recovery_wrapped] {
        anyhow::ensure!(
            B64.decode(w).is_ok_and(|w| !w.is_empty()),
            "a wrapping is not base64"
        );
    }
    Ok(())
}

/// Unwrap `row` with the host key.
fn open_host_wrapping(
    project_id: &str,
    row: &StoredDataKey,
    key_id: &DataKeyId,
    host: &HostKey,
) -> Result<DataKey> {
    let wrapped = B64
        .decode(&row.host_wrapped)
        .with_context(|| format!("data key for {project_id}: host wrapping is not base64"))?;
    // A failure here means the host key file changed or the row was tampered with: never fall
    // back to anything, surface it.
    wrap::from_host(host, &wrapped, context(project_id, row, key_id))
        .with_context(|| format!("data key for {project_id} does not unwrap with this host key"))
}

/// The state of `row`'s key. Pending rows are unwrapped too, so a key wrapped under a stale or
/// wrong host key is caught before it is ever confirmed, not after.
fn state_of(
    project_id: &str,
    row: &StoredDataKey,
    key_id: DataKeyId,
    host: &HostKey,
) -> Result<DataKeyState> {
    let key = open_host_wrapping(project_id, row, &key_id, host)?;
    Ok(match row.confirmed_unix {
        None => DataKeyState::Pending { key_id },
        Some(_) => DataKeyState::Confirmed { key_id, key },
    })
}

fn context<'a>(
    project_id: &'a str,
    row: &'a StoredDataKey,
    key_id: &'a DataKeyId,
) -> KeyContext<'a> {
    KeyContext {
        project_id,
        project_generation: &row.project_generation,
        key_id,
    }
}

/// Unwrap `row` with the recovery identity.
fn recover_row(
    project_id: &str,
    row: &StoredDataKey,
    key_id: &DataKeyId,
    recovery: &Identity,
) -> Result<DataKey> {
    let wrapped = B64
        .decode(&row.recovery_wrapped)
        .with_context(|| format!("data key for {project_id}: recovery wrapping is not base64"))?;
    wrap::from_recovery(recovery, &wrapped, context(project_id, row, key_id))
        .with_context(|| format!("data key for {project_id} does not open with this recovery key"))
}

/// Wrap every key again under a new host key, from its recovery wrapping: rows left by an
/// unfinished delete too, as everything in the store stays openable. Pending keys stay pending
/// (P0-KEY-1 asks for a copy confirmed off-host, which the next one is). `host` is asked only
/// once every key has opened; if any doesn't, all that don't are named and nothing is written.
pub(super) fn rewrap_in(
    txn: &redb::WriteTransaction,
    recovery: &Identity,
    host: impl FnOnce() -> Result<HostKey>,
) -> Result<usize> {
    let mut table = txn.open_table(PROJECT_DATA_KEYS)?;
    let (mut keys, mut failed) = (Vec::new(), Vec::new());
    for entry in table.iter()? {
        let (k, v) = entry?;
        let id = k.value().to_string();
        let opened = decode_row(&id, v.value()).and_then(|(row, key_id)| {
            let key = recover_row(&id, &row, &key_id, recovery)?;
            Ok((row, key_id, key))
        });
        match opened {
            Ok((row, key_id, key)) => keys.push((id, row, key_id, key)),
            Err(e) => failed.push(format!("{e:#}")),
        }
    }
    anyhow::ensure!(
        failed.is_empty(),
        "{} of {} data keys can't be recovered: {}",
        failed.len(),
        failed.len() + keys.len(),
        failed.join("; ")
    );
    let host = host()?;
    for (id, row, key_id, key) in &mut keys {
        row.host_wrapped = B64.encode(wrap::for_host(&host, key, context(id, row, key_id)));
        table.insert(id.as_str(), serde_json::to_vec(row)?.as_slice())?;
    }
    Ok(keys.len())
}

fn other_incarnation(project_id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "project {project_id} was deleted and re-registered since this data was taken: \
         not using the new project's data key"
    )
}

impl Store {
    /// The data key state of project `project_id` in incarnation `generation` (the generation
    /// read when the caller took the data it will seal). `Missing` if it has no key yet; an
    /// error if the key belongs to another incarnation.
    pub fn project_data_key(
        &self,
        project_id: &str,
        generation: &str,
        host: &HostKey,
    ) -> Result<DataKeyState> {
        let txn = self.db.begin_read()?;
        // A project deleted (or re-registered) since the caller read `generation` gets no key,
        // even in the window before teardown removes its row.
        let registered = match txn.open_table(PROJECTS)?.get(project_id)? {
            Some(data) => serde_json::from_slice::<Project>(data.value())?.generation,
            None => None,
        };
        if registered.as_deref() != Some(generation) {
            return Err(other_incarnation(project_id));
        }
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let Some(v) = table.get(project_id)? else {
            return Ok(DataKeyState::Missing);
        };
        let (row, key_id) = decode_row(project_id, v.value())?;
        if row.project_generation != generation {
            return Err(other_incarnation(project_id));
        }
        state_of(project_id, &row, key_id, host)
    }

    /// Mint the data key of `project_id` in incarnation `generation` if it has none (wrapped
    /// under `host` and to `recovery`), and return its state. A new key starts
    /// [`DataKeyState::Pending`]. Refuses a project that isn't registered, or is registered
    /// under another generation, so a delete racing this can't leave a key behind for a
    /// recreated slug.
    pub fn ensure_project_data_key(
        &self,
        project_id: &str,
        generation: &str,
        host: &HostKey,
        recovery: &Recipient,
    ) -> Result<DataKeyState> {
        let txn = self.db.begin_write()?;
        let state = {
            let current = match txn.open_table(PROJECTS)?.get(project_id)? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?.generation,
                None => anyhow::bail!("no project {project_id}: not minting a data key"),
            };
            if current.as_deref() != Some(generation) {
                return Err(other_incarnation(project_id));
            }
            let mut table = txn.open_table(PROJECT_DATA_KEYS)?;
            let existing = table.get(project_id)?.map(|v| v.value().to_vec());
            if let Some(bytes) = existing {
                let (row, key_id) = decode_row(project_id, &bytes)?;
                if row.project_generation != generation {
                    // Teardown deletes the row; one outliving its project is a bug to surface.
                    anyhow::bail!("data key row for {project_id} is from another incarnation");
                }
                state_of(project_id, &row, key_id, host)?
            } else {
                let key = DataKey::generate();
                let key_id = DataKeyId::random();
                let mut row = StoredDataKey {
                    key_id: key_id.to_hex(),
                    project_generation: generation.to_string(),
                    host_wrapped: String::new(),
                    recovery_wrapped: String::new(),
                    created_unix: now_unix(),
                    confirmed_unix: None,
                };
                let ctx = context(project_id, &row, &key_id);
                let host_wrapped = B64.encode(wrap::for_host(host, &key, ctx));
                let recovery_wrapped = B64.encode(wrap::for_recovery(recovery, &key, ctx)?);
                row.host_wrapped = host_wrapped;
                row.recovery_wrapped = recovery_wrapped;
                table.insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
                DataKeyState::Pending { key_id }
            }
        };
        txn.commit()?;
        Ok(state)
    }

    /// Every pending key, as `(project_id, key_id)`. The backup job reads this *before* taking
    /// the control-store snapshot it will send, so the list never names a key the snapshot
    /// lacks.
    pub fn pending_project_data_keys(&self) -> Result<Vec<(String, DataKeyId)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            let (row, key_id) = decode_row(k.value(), v.value())?;
            if row.confirmed_unix.is_none() {
                out.push((k.value().to_string(), key_id));
            }
        }
        Ok(out)
    }

    /// Every project with a data key, pending or confirmed. A key is minted before anything of
    /// a project's moves to the slow tier, so no other project can hold a moved object.
    pub fn projects_with_data_keys(&self) -> Result<Vec<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            out.push(entry?.0.value().to_string());
        }
        Ok(out)
    }

    /// Mark keys confirmed once a control-store backup holding them is in every off-host copy.
    /// A listed key is confirmed only if it is still that project's key (a project deleted and
    /// recreated meanwhile has a new, still-pending one). Returns how many were confirmed.
    pub fn confirm_project_data_keys(&self, keys: &[(String, DataKeyId)]) -> Result<usize> {
        let now = now_unix();
        let txn = self.db.begin_write()?;
        let mut confirmed = 0;
        {
            let mut table = txn.open_table(PROJECT_DATA_KEYS)?;
            for (project_id, key_id) in keys {
                let Some(bytes) = table.get(project_id.as_str())?.map(|v| v.value().to_vec())
                else {
                    continue;
                };
                let (mut row, current) = decode_row(project_id, &bytes)?;
                if current != *key_id || row.confirmed_unix.is_some() {
                    continue;
                }
                row.confirmed_unix = Some(now);
                table.insert(project_id.as_str(), serde_json::to_vec(&row)?.as_slice())?;
                confirmed += 1;
            }
        }
        txn.commit()?;
        Ok(confirmed)
    }

    /// Forget the project's data key (project teardown). Idempotent.
    pub fn delete_project_data_key(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(PROJECT_DATA_KEYS)?.remove(project_id)?;
        txn.commit()?;
        Ok(())
    }

    /// Unwrap a project's key with the **recovery** identity — the hand-restore path, run on a
    /// restored copy of the control store with the host key gone. Pending keys are returned
    /// too: a restore wants every key the backup holds.
    pub fn recover_project_data_key(
        &self,
        project_id: &str,
        recovery: &Identity,
    ) -> Result<Option<RecoveredDataKey>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let Some(v) = table.get(project_id)? else {
            return Ok(None);
        };
        let (row, key_id) = decode_row(project_id, v.value())?;
        let key = recover_row(project_id, &row, &key_id, recovery)?;
        Ok(Some(RecoveredDataKey {
            key_id,
            project_generation: row.project_generation,
            key,
        }))
    }

    /// Check that every data key opens with `host` to the very key `recovery` opens, pending ones
    /// included; returns how many there are. For a store about to go live on a new machine: a key
    /// that didn't would be found out at the first backup or read, the recovery key long put away.
    pub fn verify_host_wrappings(&self, recovery: &Identity, host: &HostKey) -> Result<usize> {
        // Derived from the whole key, so equal only if the keys are.
        let probe = jkbase_seal::ObjectId::from_bytes([0; 16]);
        let txn = self.db.begin_read()?;
        let mut checked = 0;
        for entry in txn.open_table(PROJECT_DATA_KEYS)?.iter()? {
            let (k, v) = entry?;
            let id = k.value();
            let (row, key_id) = decode_row(id, v.value())?;
            let ours = open_host_wrapping(id, &row, &key_id, host)?;
            let theirs = recover_row(id, &row, &key_id, recovery)?;
            anyhow::ensure!(
                ours.object_key(&probe) == theirs.object_key(&probe),
                "data key for {id}: the host key opens another key than the recovery key does"
            );
            checked += 1;
        }
        Ok(checked)
    }
}

/// A key opened with the recovery identity ([`Store::recover_project_data_key`]).
pub struct RecoveredDataKey {
    pub key_id: DataKeyId,
    pub project_generation: String,
    pub key: DataKey,
}
