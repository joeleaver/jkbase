//! What a project's owner is shown of its off-server backups: `GET /projects/{id}/backup` and
//! `GET /projects/{id}/backup/waiting`, as the control API serves them and the CLI prints them.
//!
//! Bucket and key names in here are the tenant's own text, sent as they are: whoever shows them
//! on a terminal escapes them ([`printable`]).

use serde::{Deserialize, Serialize};

/// Most waiting files one page holds.
pub const WAITING_PAGE_MAX: usize = 500;
/// Files in a page if none are asked for.
pub const WAITING_PAGE_DEFAULT: usize = 100;

/// One project's backups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub project_id: String,
    /// This server sends backups away. If not, nothing here is being backed up off it, and
    /// `limit` and `files` are `None`; copies an earlier setting made still show.
    pub on: bool,
    /// What has had, or is due, a copy.
    pub items: Vec<BackedUp>,
    pub limit: Option<BackupLimit>,
    /// Files not backed up yet. `None` while `on`: the figures couldn't be read, which is not
    /// "none waiting".
    pub files: Option<FilesWaiting>,
}

/// Something of the project's that is copied as one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackedUp {
    /// `files`, `database`, `mail` or `disk`.
    pub kind: String,
    /// When it was first due a copy (unix secs).
    pub since_unix: u64,
    /// The last copy of each schedule not found bad; `None` if there is none.
    pub nightly: Option<CopyTimes>,
    pub hourly: Option<CopyTimes>,
    /// A copy newer than those was checked and found bad.
    pub newer_copy_bad: bool,
}

/// One copy's times, in unix secs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyTimes {
    /// What a restore of it brings back: the data as it was then.
    pub data_unix: u64,
    pub finished_unix: u64,
    /// When it was checked and found good; `None` if it wasn't checked yet.
    pub checked_unix: Option<u64>,
}

/// How much may be sent away: one limit for all the projects of the project's owner together,
/// and what counts against it, deleted projects' copies included until they expire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupLimit {
    pub used_bytes: u64,
    pub used_files: u64,
    /// Of those, copies of overwritten and deleted files, which count until they expire.
    pub replaced_bytes: u64,
    pub limit_bytes: u64,
    pub limit_files: u64,
    /// The fuller of bytes and files.
    pub used_percent: u64,
    /// Since when it has been reached, if it is.
    pub full_since_unix: Option<u64>,
}

/// The project's files that are backed up nowhere yet as they are now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesWaiting {
    pub files: u64,
    pub bytes: u64,
    /// Since about when the longest waiting has; `None` with none waiting.
    pub since_unix: Option<u64>,
    /// `None` with none waiting.
    pub why: Option<WaitingWhy>,
    /// Slow-class files not moved to the slow tier yet: not in the counts above, and no copy
    /// holds them until they are.
    pub slow_pending_files: u64,
    pub slow_pending_bytes: u64,
}

/// Why files wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitingWhy {
    /// Their turn hasn't come yet.
    Queued,
    /// The owner's limit is reached.
    LimitReached,
    /// The project's encryption key isn't safely off the server yet: the next round sends.
    KeyPending,
    /// Sending them fails; it is tried again.
    SendingFailing,
    /// A reason a newer server gives.
    #[serde(other)]
    Unknown,
}

/// One page of the files that wait, first to be sent first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingFilesPage {
    /// See [`BackupSummary::on`].
    pub on: bool,
    pub files: Vec<WaitingFile>,
    /// The `cursor` of the next page; `None` after the last.
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingFile {
    pub bucket: String,
    pub key: String,
    pub bytes: u64,
    /// Since when some version of it has been backed up nowhere; not when the file was written.
    pub since_unix: Option<u64>,
    /// An older version is backed up: a restore would bring that one back.
    pub older_backed_up: bool,
}

/// `text` with nothing left in it that a terminal or a log acts on: control characters, line
/// breaks, and the invisible ones that reorder or hide text, each as its escape. A backslash is
/// doubled, so no name can pass for another's escaped form.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let hidden = matches!(c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}');
        if c.is_control() || c == '\\' || hidden {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_reach_a_terminal_as_plain_text() {
        assert_eq!(printable(""), "");
        assert_eq!(printable("a b/ü.jpg"), "a b/ü.jpg");
        assert_eq!(printable("\x1b[2J\r\n\t"), "\\u{1b}[2J\\r\\n\\t");
        assert_eq!(printable("\u{9b}31m\u{7f}"), "\\u{9b}31m\\u{7f}");
        assert_eq!(printable("a\u{202e}gpj\u{200b}"), "a\\u{202e}gpj\\u{200b}");
        assert_eq!(printable("a\\n"), "a\\\\n");
    }

    /// An older client meets a newer server's reason without failing.
    #[test]
    fn an_unknown_reason_is_read() {
        let why = |s: &str| serde_json::from_str::<WaitingWhy>(s).unwrap();
        assert_eq!(why("\"limit-reached\""), WaitingWhy::LimitReached);
        assert_eq!(why("\"on-holiday\""), WaitingWhy::Unknown);
    }
}
