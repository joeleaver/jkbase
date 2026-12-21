//! The backup keys as the rest of the server sees them. The type is the control crate's
//! because `AppState` carries it; the backup job and the slow-tier mover share the one `Arc`
//! [`super::start`] loads, so the host key is read from disk once and never copied.

pub(crate) use jkbase_control::backup_keys::BackupKeys;
