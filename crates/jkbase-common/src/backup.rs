//! What a project's owner is shown of its off-server backups: `GET /projects/{id}/backup` and
//! `GET /projects/{id}/backup/waiting`, as the control API serves them and the CLI prints them.
//!
//! Bucket and key names in here are the tenant's own text, sent as they are: whoever shows them
//! on a terminal escapes them ([`printable`]).

use icu_properties::props::{DefaultIgnorableCodePoint, GeneralCategory, GeneralCategoryGroup};
use icu_properties::{CodePointMapData, CodePointSetData};
use serde::{Deserialize, Serialize};

/// Most waiting files one page holds.
pub const WAITING_PAGE_MAX: usize = 500;
/// Files in a page if none are asked for.
pub const WAITING_PAGE_DEFAULT: usize = 100;

/// No nightly copy finished for this long: something is wrong. One is due after a day and has a
/// day to finish. What the owner reads as late is what the operator is alerted of.
pub const LATE_AFTER_SECS: u64 = 2 * 24 * 60 * 60;

/// One project's backups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub project_id: String,
    /// This server sends backups away. If not, nothing here is being backed up off it, and
    /// `limit` and `files` are `None`; copies an earlier setting made still show.
    pub on: bool,
    /// What the project has that is copied, had a copy yet or not; while not `on`, what had one.
    pub items: Vec<BackedUp>,
    /// Kinds nothing copies off this server, whether or not the project has any: `disk`, and `mail`
    /// while not `on`.
    pub not_covered: Vec<String>,
    pub limit: Option<BackupLimit>,
    /// Its object store's files. `None` while `on`: the figures couldn't be read, which is not
    /// "none waiting".
    pub files: Option<FilesWaiting>,
    /// The app's data disk. Left out by a server that doesn't offer to back it up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<crate::disk_backup::DiskBackup>,
}

/// What an owner is told when the newest copy of an app's disk was found bad. The verdict doesn't
/// say whether the copy was lost or altered after it was taken or the disk itself is damaged, so
/// this holds for both. Never the check's own reason: it may quote the tenant's bytes.
pub const BAD_DISK_COPY: &str = "The newest copy can't be used. The last good one, if there is \
    one, is kept however old it gets. If this goes on, the app's DISK itself may be damaged: \
    save its data elsewhere.";

/// Something of the project's that is copied as one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackedUp {
    /// `files`, `database`, `mail` or `disk`.
    pub kind: String,
    /// When it was first due a copy, or first had one (unix secs); `None` if neither was noted
    /// yet.
    pub since_unix: Option<u64>,
    /// The last copy of each schedule not found bad, and not expired; `None` if there is none.
    pub nightly: Option<CopyTimes>,
    pub hourly: Option<CopyTimes>,
    /// A copy newer than those was checked and found bad.
    pub newer_copy_bad: bool,
    /// No nightly copy, bad or not, was finished in the last [`LATE_AFTER_SECS`], nor did its
    /// first fall due since.
    pub late: bool,
    /// Nightly copies that ran out of time since, if any. An older server doesn't say.
    #[serde(default)]
    pub out_of_time: Option<OutOfTime>,
    /// Of `mail`: the last copy that was checked and passed, maybe not the last one made. `None` for
    /// every other kind, and from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked: Option<CheckedCopy>,
}

/// A copy, and how far its check went: never said to be good without that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckedCopy {
    pub copy: CopyTimes,
    /// What was opened and read: `mail`, the letters. More may be named later (`calendars`,
    /// `contacts`, `files`); what isn't named wasn't checked.
    pub read: Vec<String>,
    /// The mail server's log ends in the middle of a write, so the newest changes may be missing, nobody
    /// can say how many. `None`: the check didn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_may_be_missing: Option<bool>,
}

/// Nightly copies begun since the last finished one, or ever, and dropped: they didn't finish in
/// the time a copy has, whatever held them up. One lost to a server restart isn't counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutOfTime {
    pub copies: u64,
    /// The project's files when the last of them began.
    pub files: u64,
}

/// One copy's times, in unix secs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyTimes {
    /// What a restore of it brings back: the data as it was then.
    pub data_unix: u64,
    pub finished_unix: u64,
    /// When it was checked and found good; `None` if it wasn't checked yet. Of `mail`, see
    /// [`CheckedCopy::read`].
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
    /// No room is left for even an empty file, as of this answer.
    pub full: bool,
    /// While `full`: since when it has been so, or within 5% of it. `None` if not noted yet.
    pub full_since_unix: Option<u64>,
}

/// How the files in the project's object store stand. **A file sent is not yet backed up:** a
/// restore starts from an index copy and brings back what that names, so all of them are only
/// if [`Self::all_backed_up`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesWaiting {
    /// Whether the last copy knows of every change.
    pub copy: LastCopy,
    /// Files not sent yet as they are now.
    pub files: u64,
    pub bytes: u64,
    /// Since about when the longest waiting has; `None` with none waiting.
    pub since_unix: Option<u64>,
    /// `None` with none waiting.
    pub why: Option<WaitingWhy>,
    /// Of `files`, those the server last couldn't read from its own disk, or not as they were
    /// stored: whatever holds the others up, these wait until it can or they are replaced. An older
    /// server doesn't say.
    #[serde(default)]
    pub unreadable_files: u64,
    /// Slow-class files with content not moved to the slow tier yet: not in the counts above,
    /// and no copy holds them until they are.
    pub slow_pending_files: u64,
    pub slow_pending_bytes: u64,
    /// Files in the slow tier. That is off this server, and the only place they are: a copy
    /// names them there but doesn't hold them.
    pub slow_files: u64,
    pub slow_bytes: u64,
}

impl FilesWaiting {
    /// Every file could be restored as it is now, unless the copy is yet to be found bad.
    pub fn all_backed_up(&self) -> bool {
        self.copy == LastCopy::Current && self.files == 0 && self.slow_pending_files == 0
    }
}

/// The last good copy of the object store's index against the object store now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LastCopy {
    /// The project has no object store: there is nothing to copy.
    NoStore,
    /// There is none: no file can be restored, sent or not.
    Missing,
    /// Something changed since it was taken, or a newer one was found bad: a restore brings the
    /// files back as that copy has them.
    Behind,
    /// Nothing changed since, sending included. It still lacks the files that waited then and do now.
    Current,
    /// What a newer server says.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Why files wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitingWhy {
    /// Nothing is known to hold them up: their turn hasn't come, or the server restarted since.
    Queued,
    /// The next one doesn't fit in what is left of the owner's limit, perhaps before that is
    /// all used: a big file can be held back at any use of it.
    LimitReached,
    /// The project's encryption key isn't safely off the server yet: the next round sends.
    KeyPending,
    /// Sending them fails; it is tried again.
    SendingFailing,
    /// The server can't read any of them from its own disk as they were stored: damaged, perhaps
    /// lost. It tries again, but no backup has them as they are now.
    Unreadable,
    /// A reason a newer server gives.
    #[serde(other)]
    Unknown,
}

/// One page of the files not sent yet, first to be sent first.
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
    /// Since when some version of it has been sent nowhere; not when the file was written.
    pub since_unix: Option<u64>,
    /// An older version was sent: a restore brings that one back, once a copy names it.
    pub older_sent: bool,
    /// The server last couldn't read it from its own disk, or not as it was stored. An older
    /// server doesn't say.
    #[serde(default)]
    pub unreadable: bool,
    /// It could, but the bytes weren't those stored. An older server doesn't say.
    #[serde(default)]
    pub altered: bool,
}

/// `text` with nothing left in it that a terminal or a log acts on, nor that can't be seen:
/// controls, line breaks, characters that reorder or hide text or show nothing, each as its
/// escape. A backslash is doubled, so no name can pass for another's escaped form.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || unseen(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// By Unicode property, so none is forgotten: controls, formats, private, unassigned (`Other`),
/// spaces and breaks but the plain space (`Separator`), and what a renderer shows nothing for
/// (`Default_Ignorable_Code_Point`: fillers, joiners, variation selectors). Two are symbols by
/// property and blank by design: the empty Braille pattern and the null notehead. Marks that
/// combine are seen, so decomposed and Indic text stays as it is.
fn unseen(c: char) -> bool {
    let group = CodePointMapData::<GeneralCategory>::new().get(c);
    c != ' '
        && (GeneralCategoryGroup::Other.contains(group)
            || GeneralCategoryGroup::Separator.contains(group)
            || CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
            || matches!(c, '\u{2800}' | '\u{1d159}'))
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

    /// Two names that look the same print differently, whatever hides the difference; text that
    /// is seen, in any script, stays readable.
    #[test]
    fn no_character_is_printed_unseen() {
        let unseen = "\u{34f}\u{ad}\u{115f}\u{1160}\u{17b4}\u{180e}\u{200d}\u{2028}\u{2060}\u{2800}\
                      \u{3000}\u{3164}\u{a0}\u{fe0f}\u{feff}\u{ffa0}\u{fff9}\u{e000}\u{378}\u{1d159}\
                      \u{e0001}\u{e0100}\u{10ffff}";
        for c in unseen.chars() {
            assert_eq!(printable(&c.to_string()), format!("\\u{{{:x}}}", c as u32));
        }
        let seen = "e\u{301} हिन्दी ไทย עברית 日本 \u{1f600} \"'<&";
        assert_eq!(printable(seen), seen);
    }

    /// Nothing unsent, unmoved, uncopied or not understood counts as backed up.
    #[test]
    fn all_backed_up_needs_a_current_copy_and_nothing_waiting() {
        let current = FilesWaiting {
            copy: LastCopy::Current,
            slow_files: 2,
            slow_bytes: 9,
            ..FilesWaiting::default()
        };
        assert!(current.all_backed_up());
        for copy in [
            LastCopy::NoStore,
            LastCopy::Missing,
            LastCopy::Behind,
            LastCopy::Unknown,
        ] {
            assert!(
                !FilesWaiting { copy, ..current }.all_backed_up(),
                "{copy:?}"
            );
        }
        assert!(
            !FilesWaiting {
                files: 1,
                ..current
            }
            .all_backed_up()
        );
        assert!(
            !FilesWaiting {
                slow_pending_files: 1,
                ..current
            }
            .all_backed_up()
        );
        let newer: LastCopy = serde_json::from_str("\"twice\"").unwrap();
        assert_eq!(newer, LastCopy::Unknown);
    }

    /// An older client meets a newer server's reason without failing.
    #[test]
    fn an_unknown_reason_is_read() {
        let why = |s: &str| serde_json::from_str::<WaitingWhy>(s).unwrap();
        assert_eq!(why("\"limit-reached\""), WaitingWhy::LimitReached);
        assert_eq!(why("\"on-holiday\""), WaitingWhy::Unknown);
        assert_eq!(why("\"unreadable\""), WaitingWhy::Unreadable);
    }

    /// An older server's answer, which knows of no unreadable files, is read as none.
    #[test]
    fn an_answer_without_unreadable_files_is_read() {
        let mut v = serde_json::to_value(FilesWaiting::default()).unwrap();
        assert!(
            v.as_object_mut()
                .unwrap()
                .remove("unreadable_files")
                .is_some()
        );
        assert_eq!(
            serde_json::from_value::<FilesWaiting>(v).unwrap(),
            FilesWaiting::default()
        );
        let file = r#"{"bucket":"b","key":"k","bytes":1,"since_unix":null,"older_sent":false}"#;
        assert!(
            !serde_json::from_str::<WaitingFile>(file)
                .unwrap()
                .unreadable
        );
    }
}
