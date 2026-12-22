//! The files limit of the off-host backup (docs/cold-storage-tier-design.md, "A limit on files
//! that keep changing"). Every version sent to Virginia is locked for 30 days, so a tenant
//! overwriting files all day would otherwise fill it with versions nobody can delete. An owner
//! may hold at most twice its storage quota, and twice its object-count quota in files.
//!
//! - **Used** = what its projects' current copies name ([`BACKUP_NAMED`], set by the sender from
//!   the index's counters) + versions no longer named but still locked ([`BACKUP_TAIL`]) + what
//!   is in flight ([`BACKUP_RESERVED`]).
//! - **Limit** = 2 × Σ `storage_bytes_max` and 2 × Σ `max_objects` over the owner's live projects.
//! - **Keyed by owner, never purged with a project** (the [`LedgerOwner`] framing of the slow
//!   ledger). A delete moves the project's named totals into the owner's tail in the
//!   transaction that removes its row: they are still locked off-host, and deleting and
//!   recreating a project (or spreading over many) must not reset the limit.
//! - **A deleted incarnation still counts until its tombstone clears** (P0-LED-2). Its sender
//!   is cut mid-version by the delete's drain, and its root is released after: files uploaded
//!   or in flight then are in neither named total nor outbox. Both write here under the
//!   tombstone's generation (tail by file id; a later named total only tops the tail up by
//!   what exceeds the retired one), before the root that lists them is removed.
//! - **Idempotent outbox.** The engine hands over each off-host file that left the named set,
//!   keyed by file id (a segment resent after a crash is two files, both locked);
//!   [`BACKUP_TAIL_SEEN`] remembers it (per project generation) until its tail runs out, after
//!   which a replay is skipped as expired anyway.
//! - **Reserve before sending.** [`Store::reserve_backup`] checks and books in one transaction,
//!   so two sends can't both fit in the last room. The same transaction moves the owner's level
//!   (ok / 80% / 100%) and queues a notice per transition: each fires once, with hysteresis so a
//!   usage hovering at a threshold doesn't mail the tenant every pass. The level is usage only;
//!   a refused send is recorded apart ([`LimitState::last_refused`]) and queues no notice.

use super::slow_ledger::{MAX_ID, ensure_plain, prefix_range};
use super::txn::ReadTxn;
use super::*;
use redb::ReadableTableMetadata;

/// How long a sent version stays locked off-host (Compliance mode).
pub const BACKUP_LOCK_DAYS: u64 = 30;
const DAY: u64 = 86_400;
const NOTICE_SEQ: &str = "limit_notice_seq";

/// Bytes and files, counted together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
}

impl Usage {
    pub fn plus(self, o: Usage) -> Usage {
        Usage {
            bytes: self.bytes.saturating_add(o.bytes),
            files: self.files.saturating_add(o.files),
        }
    }

    fn minus(self, o: Usage) -> Usage {
        Usage {
            bytes: self.bytes.saturating_sub(o.bytes),
            files: self.files.saturating_sub(o.files),
        }
    }

    pub(super) fn is_zero(&self) -> bool {
        self.bytes == 0 && self.files == 0
    }
}

/// What one project's current copies name off-host, for the incarnation `generation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedRow {
    pub bytes: u64,
    pub files: u64,
    pub generation: String,
}

/// How close an owner is to its limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LimitLevel {
    #[default]
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "80")]
    Warn,
    /// At the limit: new versions wait to be sent.
    #[serde(rename = "100")]
    Full,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitState {
    pub level: LimitLevel,
    /// When the level last changed (unix secs); 0 = never.
    pub since: u64,
    /// When a send last didn't fit (unix secs); 0 = never. Not a level: one large
    /// all-or-nothing send can wait at any usage, and a notice per refusal would spam.
    #[serde(default)]
    pub last_refused: u64,
}

/// An owner, owned: what a notice names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackupOwner {
    Tenant(String),
    Project(String),
}

impl BackupOwner {
    pub fn as_ledger(&self) -> LedgerOwner<'_> {
        match self {
            Self::Tenant(t) => LedgerOwner::Tenant(t),
            Self::Project(p) => LedgerOwner::Project(p),
        }
    }
}

impl From<LedgerOwner<'_>> for BackupOwner {
    fn from(o: LedgerOwner<'_>) -> Self {
        match o {
            LedgerOwner::Tenant(t) => Self::Tenant(t.to_string()),
            LedgerOwner::Project(p) => Self::Project(p.to_string()),
        }
    }
}

/// One level transition, for the operator alert and the tenant's notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitNotice {
    pub owner: BackupOwner,
    pub from: LimitLevel,
    pub to: LimitLevel,
    pub at: u64,
    pub used: Usage,
    pub limit: Usage,
}

/// An off-host file that left a project's named set: still locked from its upload.
#[derive(Debug, Clone)]
pub struct TailEntry<'a> {
    /// The off-host file id: the idempotency key. Not the segment id: one segment can be sent
    /// as several files (a resend after a crash), each locked and each counted.
    pub file_id: &'a str,
    pub bytes: u64,
    /// When it reached Virginia (unix secs).
    pub sent_unix: u64,
}

/// What [`Store::reserve_backup`] decided.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserve {
    Granted,
    /// It doesn't fit: the caller waits for older versions to run out.
    Refused,
}

/// An owner's position against its limit, for the console and CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupUsage {
    pub named: Usage,
    pub tail: Usage,
    pub reserved: Usage,
    pub limit: Usage,
    pub state: LimitState,
}

impl BackupUsage {
    pub fn used(&self) -> Usage {
        self.named.plus(self.tail).plus(self.reserved)
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(
    v: Option<redb::AccessGuard<'_, &[u8]>>,
) -> Result<Option<T>> {
    v.map(|v| serde_json::from_slice(v.value()))
        .transpose()
        .map_err(Into::into)
}

fn owner_of(p: &Project) -> LedgerOwner<'_> {
    LedgerOwner::of(p.tenant_id.as_deref(), &p.id)
}

/// `project_id`'s row if it is registered under exactly `generation`.
fn current_project(
    txn: &impl ReadTxn,
    project_id: &str,
    generation: &str,
) -> Result<Option<Project>> {
    let row: Option<Project> = decode(txn.read_table(PROJECTS)?.get(project_id)?)?;
    Ok(row.filter(|p| p.generation.as_deref() == Some(generation)))
}

/// Who the incarnation `generation` of `project_id` counts against, if it still may count.
enum Incarnation {
    Live(Project),
    /// Deleted, cleanup pending: the tombstone names the generation (P0-LED-2). A tombstone
    /// blocks registering the id, so no other incarnation can share it meanwhile.
    Deleted(ProjectTombstone),
}

impl Incarnation {
    fn find(txn: &impl ReadTxn, project_id: &str, generation: &str) -> Result<Option<Self>> {
        if let Some(p) = current_project(txn, project_id, generation)? {
            return Ok(Some(Self::Live(p)));
        }
        let tomb: Option<ProjectTombstone> =
            decode(txn.read_table(PROJECT_TOMBSTONES)?.get(project_id)?)?;
        Ok(tomb
            .filter(|t| t.generation.as_deref() == Some(generation))
            .map(Self::Deleted))
    }

    fn owner_key(&self) -> Result<String> {
        match self {
            Self::Live(p) => owner_of(p).key(),
            Self::Deleted(t) => LedgerOwner::of(t.tenant_id.as_deref(), &t.project_id).key(),
        }
    }
}

fn tail_key(owner: &str, day: u64) -> String {
    format!("{owner}\0{day:010}")
}

/// The tail row of a version sent at `sent`: the first UTC day boundary at or after its lock
/// runs out. Rounding up costs at most a day of room; rounding down would let an owner at its
/// limit send again while the old versions are still locked.
pub(super) fn expiry_day(sent: u64) -> u64 {
    sent.saturating_add(BACKUP_LOCK_DAYS * DAY).div_ceil(DAY)
}

/// Add `u` to the owner's tail row expiring on `day`.
pub(super) fn add_tail_in(
    txn: &redb::WriteTransaction,
    owner: &str,
    day: u64,
    u: Usage,
) -> Result<()> {
    let mut tail = txn.open_table(BACKUP_TAIL)?;
    let key = tail_key(owner, day);
    let row: Usage = decode(tail.get(key.as_str())?)?.unwrap_or_default();
    tail.insert(key.as_str(), serde_json::to_vec(&row.plus(u))?.as_slice())?;
    Ok(())
}

/// When the tail row of expiry `day` stops counting (unix secs).
pub(super) fn tail_expiry(day: u64) -> u64 {
    day.saturating_mul(DAY)
}

/// Move the deleted `project`'s named totals into its owner's tail, inside the transaction that
/// removes its row. They count from now: every named version was sent by now, so at least as
/// long as its real lock. An unkeyable owner fails the delete; owner ids are server-minted
/// (tenant ids by `auth::generate_id`, project ids validated slugs) so no tenant can make one,
/// and failing beats dropping locked bytes from the ledger.
/// Returns what moved, for the tombstone (P0-LED-2).
pub(super) fn retire_named_in(txn: &redb::WriteTransaction, project: &Project) -> Result<Usage> {
    let owner = owner_of(project).key()?;
    let key = format!("{owner}\0{}", project.id);
    let removed: Option<NamedRow> = decode(txn.open_table(BACKUP_NAMED)?.remove(key.as_str())?)?;
    let u = removed.map_or(Usage::default(), |row| Usage {
        bytes: row.bytes,
        files: row.files,
    });
    if !u.is_zero() {
        add_tail_in(txn, &owner, expiry_day(now_unix()), u)?;
    }
    Ok(u)
}

/// A deleted incarnation's named total is now `now_named`: add what exceeds the retired one to
/// the tail, from now, and remember the new high mark. What it no longer names reached the
/// outbox, so the tail already has it: a lower total changes nothing.
fn top_up_retired_in(
    txn: &redb::WriteTransaction,
    mut tomb: ProjectTombstone,
    now_named: Usage,
) -> Result<bool> {
    let had = tomb.backup_retired;
    let over = now_named.minus(had);
    if over.is_zero() {
        return Ok(false);
    }
    let owner = LedgerOwner::of(tomb.tenant_id.as_deref(), &tomb.project_id).key()?;
    add_tail_in(txn, &owner, expiry_day(now_unix()), over)?;
    tomb.backup_retired = Usage {
        bytes: had.bytes.max(now_named.bytes),
        files: had.files.max(now_named.files),
    };
    txn.open_table(PROJECT_TOMBSTONES)?.insert(
        tomb.project_id.as_str(),
        serde_json::to_vec(&tomb)?.as_slice(),
    )?;
    Ok(true)
}

/// The owner's named, unexpired tail and reserved totals at `now`.
fn used_parts(txn: &impl ReadTxn, owner: &str, now: u64) -> Result<(Usage, Usage, Usage)> {
    let (lo, hi) = prefix_range(owner);
    let mut named = Usage::default();
    for e in txn
        .read_table(BACKUP_NAMED)?
        .range(lo.as_str()..hi.as_str())?
    {
        let row: NamedRow = serde_json::from_slice(e?.1.value())?;
        named = named.plus(Usage {
            bytes: row.bytes,
            files: row.files,
        });
    }
    let mut tail = Usage::default();
    for e in txn
        .read_table(BACKUP_TAIL)?
        .range(lo.as_str()..hi.as_str())?
    {
        let (k, v) = e?;
        let day: u64 = k.value()[owner.len() + 1..].parse()?;
        if tail_expiry(day) > now {
            tail = tail.plus(serde_json::from_slice(v.value())?);
        }
    }
    let reserved = decode(txn.read_table(BACKUP_RESERVED)?.get(owner)?)?.unwrap_or_default();
    Ok((named, tail, reserved))
}

/// Twice the quotas of the live projects of the owner keyed `owner`, found through
/// [`PROJECTS_BY_OWNER`]. Deleted projects add nothing; their tail still counts against what's
/// left.
fn limit_in(txn: &impl ReadTxn, owner: &str) -> Result<Usage> {
    let quotas = txn.read_table(QUOTAS)?;
    let mut limit = Usage::default();
    for p in project_owners::projects_in(txn, owner)? {
        let q: QuotaLimits = decode(quotas.get(p.id.as_str())?)?.unwrap_or(DEFAULT_QUOTA);
        limit = limit.plus(Usage {
            bytes: q.storage_bytes_max.saturating_mul(2),
            files: q.max_objects.saturating_mul(2),
        });
    }
    Ok(limit)
}

/// The fuller of the two dimensions, in permille (a used dimension with no limit is full).
fn permille(used: Usage, limit: Usage) -> u64 {
    let dim = |u: u64, l: u64| -> u64 {
        match (u, l) {
            (0, _) => 0,
            (_, 0) => u64::MAX,
            _ => ((u as u128 * 1000) / l as u128).min(u64::MAX as u128) as u64,
        }
    };
    dim(used.bytes, limit.bytes).max(dim(used.files, limit.files))
}

/// The next level, from usage alone: up at 80% / 100%, down only 5 points below the threshold
/// left, so a usage hovering at one doesn't flap.
fn next_level(current: LimitLevel, pm: u64) -> LimitLevel {
    let up = if pm >= 1000 {
        LimitLevel::Full
    } else if pm >= 800 {
        LimitLevel::Warn
    } else {
        LimitLevel::Ok
    };
    if up >= current {
        return up;
    }
    let sticky = if pm >= 950 {
        LimitLevel::Full
    } else if pm >= 750 {
        LimitLevel::Warn
    } else {
        LimitLevel::Ok
    };
    sticky.min(current)
}

/// Move `owner`'s level for `used` against `limit`, queueing a notice if it changed. A
/// `refused` send only stamps [`LimitState::last_refused`].
fn update_level_in(
    txn: &redb::WriteTransaction,
    owner: LedgerOwner<'_>,
    used: Usage,
    limit: Usage,
    refused: bool,
    now: u64,
) -> Result<()> {
    let key = owner.key()?;
    let mut states = txn.open_table(BACKUP_LIMIT_STATE)?;
    let current: LimitState = decode(states.get(key.as_str())?)?.unwrap_or_default();
    let to = next_level(current.level, permille(used, limit));
    let state = LimitState {
        level: to,
        since: if to == current.level {
            current.since
        } else {
            now
        },
        last_refused: if refused { now } else { current.last_refused },
    };
    if state != current {
        states.insert(key.as_str(), serde_json::to_vec(&state)?.as_slice())?;
    }
    if to == current.level {
        return Ok(());
    }
    let mut clocks = txn.open_table(BACKUP_STATE)?;
    let seq = clocks.get(NOTICE_SEQ)?.map_or(0, |v| v.value()) + 1;
    clocks.insert(NOTICE_SEQ, seq)?;
    let notice = LimitNotice {
        owner: owner.into(),
        from: current.level,
        to,
        at: now,
        used,
        limit,
    };
    txn.open_table(BACKUP_LIMIT_NOTICES)?.insert(
        format!("{seq:020}").as_str(),
        serde_json::to_vec(&notice)?.as_slice(),
    )?;
    Ok(())
}

impl Store {
    /// Set what `project_id`'s current copies name off-host, from the index's counters.
    /// `Some(changed)`, or `None` (nothing written) unless the project is registered under
    /// exactly `generation`, or deleted from it with cleanup pending: a stale sender must not
    /// write totals onto a recreated slug. A deleted incarnation's total is never revived, only
    /// topped up into the tail (P0-LED-2).
    /// Lowering it while versions leave: hand them to [`Self::add_backup_tail`] FIRST, so a
    /// crash in between counts them twice, never not at all.
    pub fn set_backup_named(
        &self,
        project_id: &str,
        generation: &str,
        bytes: u64,
        files: u64,
    ) -> Result<Option<bool>> {
        let txn = self.db.begin_write()?;
        let changed = match Incarnation::find(&txn, project_id, generation)? {
            None => return Ok(None),
            Some(Incarnation::Deleted(tomb)) => {
                top_up_retired_in(&txn, tomb, Usage { bytes, files })?
            }
            Some(live @ Incarnation::Live(_)) => {
                let key = format!("{}\0{project_id}", live.owner_key()?);
                let row = NamedRow {
                    bytes,
                    files,
                    generation: generation.to_string(),
                };
                let mut table = txn.open_table(BACKUP_NAMED)?;
                let old: Option<NamedRow> = decode(table.get(key.as_str())?)?;
                let changed = old.as_ref() != Some(&row);
                if changed {
                    table.insert(key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
                }
                changed
            }
        };
        txn.commit()?;
        Ok(Some(changed))
    }

    /// Count versions that left `project_id`'s named set into its owner's tail, one file each,
    /// until at least upload + [`BACKUP_LOCK_DAYS`] (rounded up to a UTC day boundary). A file
    /// already counted for this generation, or whose tail already ran out, is skipped; a
    /// `sent_unix` in the future is taken as `now`.
    /// Returns how many were counted, or `None` (nothing written) if the project is neither
    /// registered under `generation` nor deleted from it with cleanup pending (P0-LED-2).
    pub fn add_backup_tail(
        &self,
        project_id: &str,
        generation: &str,
        entries: &[TailEntry<'_>],
        now: u64,
    ) -> Result<Option<usize>> {
        ensure_plain("project id", project_id, MAX_ID)?;
        ensure_plain("generation", generation, MAX_ID)?;
        for e in entries {
            ensure_plain("file id", e.file_id, MAX_ID)?;
        }
        let txn = self.db.begin_write()?;
        let counted = {
            let Some(inc) = Incarnation::find(&txn, project_id, generation)? else {
                return Ok(None);
            };
            let owner = inc.owner_key()?;
            let mut seen = txn.open_table(BACKUP_TAIL_SEEN)?;
            let mut counted = 0;
            for e in entries {
                let day = expiry_day(e.sent_unix.min(now));
                let expires = tail_expiry(day);
                let seen_key = format!("{project_id}\0{generation}\0{}", e.file_id);
                if expires <= now || seen.get(seen_key.as_str())?.is_some() {
                    continue;
                }
                seen.insert(seen_key.as_str(), expires)?;
                add_tail_in(
                    &txn,
                    &owner,
                    day,
                    Usage {
                        bytes: e.bytes,
                        files: 1,
                    },
                )?;
                counted += 1;
            }
            counted
        };
        txn.commit()?;
        Ok(Some(counted))
    }

    /// Book `bytes` and `files` for a send by `owner`, if used + this fits its limit; else
    /// [`Reserve::Refused`] and nothing booked, so the caller waits. Either way the owner's
    /// level follows its usage in the same transaction, queueing a notice on a transition; a
    /// refusal only stamps [`LimitState::last_refused`].
    pub fn reserve_backup(
        &self,
        owner: LedgerOwner<'_>,
        bytes: u64,
        files: u64,
        now: u64,
    ) -> Result<Reserve> {
        let key = owner.key()?;
        let ask = Usage { bytes, files };
        let txn = self.db.begin_write()?;
        let outcome = {
            let (named, tail, reserved) = used_parts(&txn, &key, now)?;
            let limit = limit_in(&txn, &key)?;
            let used = named.plus(tail).plus(reserved);
            let want = used.plus(ask);
            let refused = want.bytes > limit.bytes || want.files > limit.files;
            if refused {
                update_level_in(&txn, owner, used, limit, true, now)?;
                Reserve::Refused
            } else {
                txn.open_table(BACKUP_RESERVED)?.insert(
                    key.as_str(),
                    serde_json::to_vec(&reserved.plus(ask))?.as_slice(),
                )?;
                update_level_in(&txn, owner, want, limit, false, now)?;
                Reserve::Granted
            }
        };
        txn.commit()?;
        Ok(outcome)
    }

    /// Give back a reservation once its send is done (or abandoned). Set the named totals
    /// first, so used never dips below what is off-host.
    pub fn release_backup(&self, owner: LedgerOwner<'_>, bytes: u64, files: u64) -> Result<()> {
        let key = owner.key()?;
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(BACKUP_RESERVED)?;
            let held: Usage = decode(table.get(key.as_str())?)?.unwrap_or_default();
            let left = held.minus(Usage { bytes, files });
            if left.is_zero() {
                table.remove(key.as_str())?;
            } else {
                table.insert(key.as_str(), serde_json::to_vec(&left)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Drop every reservation: at start-up, before the (single) sender runs, nothing is in
    /// flight. Returns how many owners held one.
    pub fn reset_backup_reservations(&self) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let n = {
            let mut table = txn.open_table(BACKUP_RESERVED)?;
            let n = table.len()? as usize;
            table.retain(|_, _| false)?;
            n
        };
        txn.commit()?;
        Ok(n)
    }

    /// `owner`'s usage and limit at `now`, deleted projects' tails included.
    pub fn backup_usage(&self, owner: LedgerOwner<'_>, now: u64) -> Result<BackupUsage> {
        let key = owner.key()?;
        let txn = self.db.begin_read()?;
        let (named, tail, reserved) = used_parts(&txn, &key, now)?;
        let state =
            decode(txn.open_table(BACKUP_LIMIT_STATE)?.get(key.as_str())?)?.unwrap_or_default();
        Ok(BackupUsage {
            named,
            tail,
            reserved,
            limit: limit_in(&txn, &key)?,
            state,
        })
    }

    /// Take up to `max` queued level notices, oldest first, removing them in the same
    /// transaction.
    pub fn drain_backup_notices(&self, max: usize) -> Result<Vec<LimitNotice>> {
        let txn = self.db.begin_write()?;
        let out = {
            let mut table = txn.open_table(BACKUP_LIMIT_NOTICES)?;
            let mut keys = Vec::new();
            let mut out = Vec::new();
            for e in table.iter()?.take(max) {
                let (k, v) = e?;
                keys.push(k.value().to_string());
                out.push(serde_json::from_slice(v.value())?);
            }
            for k in &keys {
                table.remove(k.as_str())?;
            }
            out
        };
        txn.commit()?;
        Ok(out)
    }

    /// Drop tail rows and remembered files that ran out by `now`. Returns (rows, ids).
    pub fn prune_backup_ledger(&self, now: u64) -> Result<(usize, usize)> {
        let txn = self.db.begin_write()?;
        let removed = {
            let mut tail = txn.open_table(BACKUP_TAIL)?;
            let mut stale = 0;
            tail.retain(|k, _| {
                let expired = k
                    .rsplit('\0')
                    .next()
                    .and_then(|d| d.parse::<u64>().ok())
                    .is_some_and(|d| tail_expiry(d) <= now);
                stale += usize::from(expired);
                !expired
            })?;
            let mut seen = txn.open_table(BACKUP_TAIL_SEEN)?;
            let mut ids = 0;
            seen.retain(|_, expires| {
                let expired = expires <= now;
                ids += usize::from(expired);
                !expired
            })?;
            (stale, ids)
        };
        txn.commit()?;
        Ok(removed)
    }
}
