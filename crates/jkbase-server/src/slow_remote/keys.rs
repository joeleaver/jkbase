//! Which project data key seals or opens a segment (design, "Encryption and keys"). Two rules
//! from the control store's key table (`jkbase_control::store::data_keys`):
//!
//! - **Only a confirmed key seals** (P0-KEY-1). A key is pending until a control-store backup
//!   holding it is off-host. A copy sealed under a pending key would be unreadable if the host
//!   died first. A project with no key gets one minted and is skipped this pass; the next
//!   backup round confirms it.
//! - **The generation is read before the data is taken** (P0-KEY-2). The mover reads it under
//!   the project's write gate, before the first segment, and passes that value.

use anyhow::{Context, Result, anyhow};
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::store::{DataKeyState, Store};
use jkbase_seal::{DataKey, HostKey, Recipient};

/// The keys the mover needs: the host key unwraps data keys, the recovery key's public half
/// wraps new ones. Borrowed from `AppState.backup_keys` ([`MoverKeys::of`]); without them
/// nothing moves.
#[derive(Clone, Copy)]
pub(crate) struct MoverKeys<'a> {
    pub(crate) host: &'a HostKey,
    pub(crate) recovery: &'a Recipient,
}

impl<'a> MoverKeys<'a> {
    /// The backup job's own keys: data keys the mover mints are wrapped exactly as the
    /// control-store backup that confirms them expects.
    pub(crate) fn of(keys: &'a BackupKeys) -> Self {
        Self {
            host: &keys.host_key,
            recovery: &keys.recovery,
        }
    }
}

/// The confirmed data key of `project_id` in incarnation `generation`, or `None` when it can't
/// seal yet. A missing key is minted (pending) so the next backup round can confirm it.
pub(crate) fn sealing_key(
    control: &Store,
    project_id: &str,
    generation: &str,
    keys: MoverKeys<'_>,
) -> Result<Option<DataKey>> {
    match control.project_data_key(project_id, generation, keys.host)? {
        DataKeyState::Confirmed { key, .. } => Ok(Some(key)),
        DataKeyState::Pending { .. } => Ok(None),
        DataKeyState::Missing => {
            control.ensure_project_data_key(project_id, generation, keys.host, keys.recovery)?;
            Ok(None)
        }
    }
}

/// The data key that opens `project_id`'s remote segments: its current incarnation's, which
/// must be confirmed (nothing was ever sealed under a pending one). A store handle outliving its
/// project gets the next incarnation's key, or none, and its reads fail authentication: never
/// another tenant's bytes.
pub(crate) fn reading_key(control: &Store, project_id: &str, host: &HostKey) -> Result<DataKey> {
    let generation = control
        .project_generation(project_id)?
        .ok_or_else(|| anyhow!("no project {project_id}"))?;
    control
        .project_data_key(project_id, &generation, host)?
        .confirmed()
        .map(|(_, key)| key)
        .with_context(|| format!("project {project_id} has no confirmed data key"))
}
