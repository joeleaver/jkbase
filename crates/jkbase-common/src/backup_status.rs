//! What the platform's operator is shown of all off-server backups: `GET /backup/status`, as
//! the control API serves it and `jkbase backup-status` prints it, and `GET /backup/watch`,
//! which the check outside the server reads.
//!
//! The first names projects by id, as the server's log does. The second goes to another
//! company's log: counts and times only, never a project, an owner or a name.

use serde::{Deserialize, Serialize};

/// All off-server backups at one look.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupStatus {
    /// When the server last looked (unix secs, as every time here). `None`: not since it started,
    /// or the last look failed; then only `alerts` says anything.
    pub looked_unix: Option<u64>,
    /// Reports are taken in: the config has `keeper_report_key`. If not, no copy is ever called
    /// good, and a keeper that stopped goes unnoticed here.
    pub reports_on: bool,
    pub last_report: Option<ReportSeen>,
    /// Files in the keeper's outbox that were refused, and why; or why it can't be read.
    pub refused: Vec<String>,
    /// When the control store last reached the provider.
    pub control_store_sent_unix: Option<u64>,
    /// Things that should be backed up, the control store aside.
    pub items: u64,
    /// Those with something wrong, shared out by owner if there are many.
    pub problems: Vec<Problem>,
    pub problems_left_out: u64,
    /// Things not in the server's catalogue that its config sets aside: no alert, and still stored.
    #[serde(default)]
    pub set_aside: u64,
    /// The keeper's emails about large deletions of the last days, as it wrote them.
    pub large_deletions: Vec<LargeDeletion>,
    /// What a person must hear now: what the check outside the server is told.
    pub alerts: Vec<String>,
}

/// The last report taken in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportSeen {
    pub run_unix: u64,
    pub received_unix: u64,
    /// `on`, `off` (the keeper's switch) or `blocked`.
    pub deletion: String,
    /// While `blocked`: each reason, as the keeper worded it.
    pub blocked_by: Vec<String>,
    /// `None`: the keeper couldn't list everything.
    pub nightly: Option<Stored>,
    pub hourly: Option<Stored>,
    /// What the keeper says of itself and the buckets, in its own words: the first of them, and how
    /// many more alerts its report had than the server keeps.
    #[serde(default)]
    pub says: Vec<String>,
    #[serde(default)]
    pub says_left_out: u64,
    /// What that run deleted, or found an earlier one had.
    #[serde(default)]
    pub gone: Went,
    /// What it was about to delete, or isn't sure it did.
    #[serde(default)]
    pub deleting: Went,
}

/// How much went, of both buckets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Went {
    pub copies: u64,
    pub files: u64,
    /// Whatever else is stored there.
    pub others: u64,
}

impl Went {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

/// What one bucket holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    pub copies: u64,
    pub files: u64,
    pub bytes: u64,
}

/// One thing that isn't backed up as it should be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub what: ProblemKind,
    /// `None` for the control store, and for an item the server doesn't know.
    pub project_id: Option<String>,
    /// `files`, `database`, `mail`, `disk`, `control-store`, `project` (its own row can't be read, so
    /// nothing of it is backed up), or `unknown`.
    pub kind: String,
    /// Its random id, if a copy was ever due.
    pub item: Option<String>,
    /// Since when; `None` if nothing says. For [`ProblemKind::NotInCatalogue`], when its newest copy
    /// arrived; `None` if that is less than two days ago.
    pub since_unix: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProblemKind {
    /// No copy was ever finished, two days after one was due.
    NeverCopied,
    /// No new copy for two days.
    NoNewCopy,
    /// No copy of the last ten days passed the keeper's check.
    NoGoodCopy,
    /// The copy checked last was found bad.
    BadCopy,
    /// The newest copy isn't at the provider any more.
    CopyGone,
    /// The newest copy, or part of it, may not be at the provider any more.
    CopyInDoubt,
    /// It was deleted, but copies of it still arrive.
    CopiedAfterDelete,
    /// The keeper has alerts about it, and the server's catalogue doesn't know it.
    NotInCatalogue,
    /// The server couldn't tell how it stands.
    Unreadable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LargeDeletion {
    pub run_unix: u64,
    pub subject: String,
    pub body: String,
}

/// `GET /backup/watch`: anything in `alerts` needs a person. With status 503, the server hasn't
/// looked since it started: ask again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchAnswer {
    pub alerts: Vec<String>,
}
