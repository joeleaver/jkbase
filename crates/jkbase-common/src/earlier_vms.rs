//! What the operator is told of the VMs that an earlier release started, and of the snapshots it left
//! (`GET /earlier-vms`). It goes when the last of them has gone. Times are unix seconds.

use serde::{Deserialize, Serialize};

/// The most days one deferral lasts.
pub const DEFERRAL_MAX_DAYS: u32 = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierVms {
    /// Since when they are being replaced. `None`: it can't be read, so none is.
    pub since_unix: Option<u64>,
    /// When those that run by then are replaced whatever they do, unless deferred.
    pub end_unix: Option<u64>,
    /// The server runs with `--earlier-launch`: none is replaced.
    pub switch_on: bool,
    pub vms: Vec<EarlierVm>,
    pub snapshots: Vec<EarlierSnapshot>,
    pub deferrals: Vec<EarlierDeferred>,
    /// The VMs asleep, of any release, whose snapshot may hold what isn't on the disk: to be woken before
    /// a server starts that can't restore it.
    pub unconfirmed_snapshots: Vec<String>,
    /// Records of snapshots that can't be read, so they are in no other number.
    pub unreadable_snapshots: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierVm {
    pub vm: String,
    pub project: String,
    pub role: String,
    pub running_since_unix: Option<u64>,
    /// Something is connected to it, or used it within the last minutes.
    pub busy: bool,
    /// How often in a row it didn't confirm a flush when it was to sleep.
    pub flush_tries: u32,
    /// When it is replaced whatever it does.
    pub end_unix: Option<u64>,
    /// Why it isn't replaced now even if asked for.
    pub let_be: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierSnapshot {
    pub vm: String,
    pub project: String,
    pub role: String,
    pub taken_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierDeferred {
    pub project: String,
    /// `None`: it can't be read, and holds until it is cleared or set anew.
    pub until_unix: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeferEarlier {
    /// From now, 1 to [`DEFERRAL_MAX_DAYS`].
    pub days: u32,
}
