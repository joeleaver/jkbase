//! How the nightly copies of a project's mail disk stand: for its owner in `GET /projects/{id}/backup`,
//! for the operator in `GET /admin/mail/planes`. Design: docs/disk-backups-design.md, "Mail disks".
//!
//! Facts only: what would be lost with the server's disk follows from them, and whoever shows them says it
//! for the state there is, never the usual "up to a day".

use crate::backup::CopyTimes;
use crate::disk_backup::DiskAttempt;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MailBackupState {
    /// Copied, and copied again when due.
    Copied,
    /// No copy yet that can be relied on.
    NoCopy,
    /// More is in use than the server can copy, so none is made. An earlier one may be there.
    TooBig,
    /// None is made until the disk is one whole state again: its restore or its server's upgrade isn't
    /// through. An earlier one may be there, and `late` counts on from it.
    OnHold,
    /// This server sends no backups away. Copies an earlier setting made still show.
    Off,
    /// The server's own records of it can't be read. Nothing else here is told.
    Unreadable,
    /// A newer server's.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailBackup {
    pub state: MailBackupState,
    /// When it was first due a copy; before the copy job ever looked, when the disk was made.
    pub since_unix: Option<u64>,
    /// The last copy not known to be bad or gone, checked or not.
    pub last_copy: Option<CopyTimes>,
    /// The last copy that was checked and passed, maybe an older one.
    pub last_checked: Option<CheckedCopy>,
    /// The newest copy was checked and found bad.
    pub newer_copy_bad: bool,
    /// No copy was finished in the last [`LATE_AFTER_SECS`](crate::backup::LATE_AFTER_SECS), nor did
    /// the first fall due since.
    pub late: bool,
    /// How the last try ended; `None` before the first. Why it failed is the operator's to know: the owner is
    /// told `too-big`, and `other` for all else.
    pub last_attempt: Option<DiskAttempt>,
}

/// A copy, and how far its check went: never said to be good without that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckedCopy {
    pub copy: CopyTimes,
    /// What was looked through: `mail`, the letters; and if the whole store was read `calendars`,
    /// `contacts` and `files` too. What isn't named wasn't checked. Of many letters or files a check may
    /// open only a sample.
    pub read: Vec<String>,
    /// The mail server's log ends in the middle of a write, so the newest changes may be missing, nobody
    /// can say how many. `false`: it shows no sign of that, which is no proof. `None`: the check didn't
    /// say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_may_be_missing: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_yet_to_come_is_read_as_unknown() {
        let sent = serde_json::to_string(&MailBackup {
            state: MailBackupState::TooBig,
            ..MailBackup::default()
        });
        let sent = sent.unwrap();
        assert!(sent.contains(r#""state":"too-big""#), "{sent}");
        let new = sent.replace("too-big", "not-yet-thought-of");
        let read: MailBackup = serde_json::from_str(&new).unwrap();
        assert_eq!(read.state, MailBackupState::Unknown);
    }
}
