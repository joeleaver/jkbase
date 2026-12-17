//! Per-project data keys for everything sent off the host (backups now, the slow tier next).
//! Design: `docs/cold-storage-tier-design.md`, "Encryption and keys".
//!
//! A key is stored only **wrapped twice** ([`jkbase_seal::wrap`]): under the host key file
//! (daily use) and to the offline recovery key (survives losing the host). Both wrappings are
//! bound to `(project_id, key_id)`, so a row copied onto another project fails to unwrap.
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
    /// Hex [`DataKeyId`]: which generation this is. Part of both wrappings' context.
    pub key_id: String,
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

fn state_of(
    project_id: &str,
    row: &StoredDataKey,
    key_id: DataKeyId,
    host: &HostKey,
) -> Result<DataKeyState> {
    if row.confirmed_unix.is_none() {
        return Ok(DataKeyState::Pending { key_id });
    }
    let wrapped = B64
        .decode(&row.host_wrapped)
        .with_context(|| format!("data key for {project_id}: host wrapping is not base64"))?;
    // A failure here means the host key file changed or the row was tampered with: never fall
    // back to anything, surface it.
    let key = wrap::from_host(
        host,
        &wrapped,
        KeyContext {
            project_id,
            key_id: &key_id,
        },
    )
    .with_context(|| format!("data key for {project_id} does not unwrap with this host key"))?;
    Ok(DataKeyState::Confirmed { key_id, key })
}

impl Store {
    /// The project's data key state, unwrapping it with `host` only once confirmed.
    pub fn project_data_key(&self, project_id: &str, host: &HostKey) -> Result<DataKeyState> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let Some(v) = table.get(project_id)? else {
            return Ok(DataKeyState::Missing);
        };
        let (row, key_id) = decode_row(project_id, v.value())?;
        state_of(project_id, &row, key_id, host)
    }

    /// Mint the project's data key if it has none (wrapped under `host` and to `recovery`), and
    /// return its state. A new key starts [`DataKeyState::Pending`]. Refuses a project that
    /// isn't registered, so a delete racing this can't leave a key behind for a recreated slug.
    pub fn ensure_project_data_key(
        &self,
        project_id: &str,
        host: &HostKey,
        recovery: &Recipient,
    ) -> Result<DataKeyState> {
        let txn = self.db.begin_write()?;
        let state = {
            if txn.open_table(PROJECTS)?.get(project_id)?.is_none() {
                anyhow::bail!("no project {project_id}: not minting a data key");
            }
            let mut table = txn.open_table(PROJECT_DATA_KEYS)?;
            let existing = table.get(project_id)?.map(|v| v.value().to_vec());
            if let Some(bytes) = existing {
                let (row, key_id) = decode_row(project_id, &bytes)?;
                state_of(project_id, &row, key_id, host)?
            } else {
                let key = DataKey::generate();
                let key_id = DataKeyId::random();
                let ctx = KeyContext {
                    project_id,
                    key_id: &key_id,
                };
                let row = StoredDataKey {
                    key_id: key_id.to_hex(),
                    host_wrapped: B64.encode(wrap::for_host(host, &key, ctx)),
                    recovery_wrapped: B64.encode(wrap::for_recovery(recovery, &key, ctx)?),
                    created_unix: now_unix(),
                    confirmed_unix: None,
                };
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
    ) -> Result<Option<(DataKeyId, DataKey)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_DATA_KEYS)?;
        let Some(v) = table.get(project_id)? else {
            return Ok(None);
        };
        let (row, key_id) = decode_row(project_id, v.value())?;
        let wrapped = B64.decode(&row.recovery_wrapped).with_context(|| {
            format!("data key for {project_id}: recovery wrapping is not base64")
        })?;
        let key = wrap::from_recovery(
            recovery,
            &wrapped,
            KeyContext {
                project_id,
                key_id: &key_id,
            },
        )
        .with_context(|| {
            format!("data key for {project_id} does not open with this recovery key")
        })?;
        Ok(Some((key_id, key)))
    }
}
