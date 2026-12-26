//! Managed mailboxes: how far the upgrade of a plane's mail server is
//! (docs/managed-mailboxes-design.md §3.6). The server that does the work writes each step down
//! **before** it takes it, so that whatever kills it, the next one knows what is on the disk.
//!
//! **No unproven version ever serves** (P0-MBX-UPGRADE). While a record is unfinished:
//! - the plane can't become `on`, which is what lets clients and deliveries in; only
//!   [`UpgradeMove::Proven`] opens it, in the transaction that ends the way back, and
//!   [`UpgradeMove::Refused`], for the version that served before, while nothing was changed;
//! - its VM may run only for the upgrade itself ([`Upgrade::lets_run`]). A plane revoked in the middle
//!   and enabled again keeps the record, and has to be put back before it starts;
//! - nothing it submits is accepted (`mail_personal.rs`): the version put back would send it again.
//!
//! One at a time on the host.

use super::mail_domains::decode;
use super::mailbox_plane::entry;
use super::txn::ReadTxn;
use super::*;
use anyhow::ensure;

/// How long the disk of before stays after a good upgrade.
pub const UPGRADE_COPY_KEPT_SECS: u64 = 7 * 24 * 3600;

/// A step this build doesn't know makes the whole row unreadable: nothing runs on it, and nothing
/// overwrites it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeStep {
    /// Begun: the gate is closed, and the old version runs or may be started. Nothing is changed.
    Asked,
    /// Its VM stays down. The disk is the old version's; the copy may be there in part.
    Copying,
    /// The copy is whole. The disk may be the new version's.
    Trying,
    /// The copy is being put in the disk's place, or is there already.
    Back,
    /// Over: the old version, on the disk it had, which it may never have left. Or the new one, if
    /// [`Upgrade::new_stays`].
    WentBack,
    /// Over: the new version serves. The copy is no way back any more, and is still there.
    Kept,
}

/// The last upgrade of a plane, on its row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upgrade {
    pub step: UpgradeStep,
    /// Also its name: later than that of the upgrade on record before it.
    pub begun_unix: u64,
    /// The copy's inode. A rename keeps it, so the disk that has it IS the copy, put back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_ino: Option<u64>,
    /// When a copy that is [`UpgradeStep::Kept`] may be deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_until_unix: Option<u64>,
    /// Why it went back. The operator's to know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// It came as far as [`UpgradeStep::Copying`], before which the disk is no longer said to be
    /// proven: if it is said again, it is of this upgrade's version.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied: bool,
    /// It ended before anything was changed ([`UpgradeMove::Refused`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// [`UpgradeStep::WentBack`], but with the new version ([`UpgradeMove::Stays`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_stays: bool,
}

impl Upgrade {
    pub fn unfinished(&self) -> bool {
        match self.step {
            UpgradeStep::WentBack | UpgradeStep::Kept => false,
            UpgradeStep::Asked | UpgradeStep::Copying | UpgradeStep::Trying | UpgradeStep::Back => {
                true
            }
        }
    }

    /// Whether the disk is one version's, whole, so that its VM may run for the upgrade.
    fn lets_run(&self) -> bool {
        matches!(self.step, UpgradeStep::Asked | UpgradeStep::Trying)
    }
}

/// Outcome of [`Store::begin_mail_upgrade`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeBegin {
    Begun(Box<MailboxPlane>),
    /// It isn't as it was seen: look again.
    Changed,
    /// Only one that serves is upgraded.
    NotOn(PlaneState),
    /// This project's isn't over, whatever its plane's state is.
    Busy(String),
    /// The copy of the upgrade before is kept until then, and wasn't given up.
    CopyKept(u64),
}

/// The next step of an upgrade, said before it is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeMove<'a> {
    /// It isn't begun, for this reason: the old version serves on. Only from the first step, with
    /// disk and image untouched.
    Refused(&'a str),
    /// The VM goes down, and its disk is copied.
    Copy,
    /// The copy is whole and on the disk for good, at this inode. The VM gets a new management
    /// secret with its new version.
    Try { copy_ino: u64 },
    /// All checks passed: the plane is `on`. From here only forward.
    Proven { now: u64 },
    /// Undo it, whatever the plane's state is by now.
    Back(&'a str),
    /// The old version's disk is in its place, its layers are in the metadata image, and nothing else
    /// of the upgrade is left. Said too early, the new version boots on the old disk, without a copy.
    IsBack,
    /// In the place of `IsBack`: the new version had passed its checks when it was interrupted, so its
    /// disk and layers stay, and nothing else is left.
    Stays,
}

impl MailboxPlane {
    /// Whether an upgrade must be ended, forward or back, before this plane may serve.
    pub fn in_upgrade(&self) -> bool {
        self.upgrade.as_ref().is_some_and(Upgrade::unfinished)
    }

    /// `Err` if an upgrade forbids its VM to run now.
    pub(super) fn upgrade_lets_run(&self) -> Result<()> {
        let upgrading = self.state == PlaneState::Upgrading;
        let may = match &self.upgrade {
            Some(u) if u.unfinished() => upgrading && u.lets_run(),
            Some(_) | None => !upgrading,
        };
        ensure!(
            may,
            "the mail server of {} is in the middle of an upgrade",
            self.project_id
        );
        Ok(())
    }
}

impl Store {
    /// Operator: begin the upgrade of the mail server of the plane seen as `seen`. From this
    /// transaction on its gate is closed in all directions. `give_up_copy`: the disk kept from the
    /// upgrade before may go.
    pub fn begin_mail_upgrade(
        &self,
        seen: &MailboxPlane,
        give_up_copy: bool,
        now: u64,
    ) -> Result<UpgradeBegin> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(UpgradeBegin::Changed);
        };
        if let Some(busy) = Self::mail_upgrade_at_work_in(&txn)? {
            return Ok(UpgradeBegin::Busy(busy));
        }
        if plane.state != PlaneState::On {
            return Ok(UpgradeBegin::NotOn(plane.state));
        }
        let kept = plane.upgrade.as_ref().and_then(|u| u.kept_until_unix);
        if let Some(until) = kept.filter(|_| !give_up_copy) {
            return Ok(UpgradeBegin::CopyKept(until));
        }
        Self::mail_vm_may_run_in(&txn, &plane.project_id)?;
        let last = plane.upgrade.as_ref().map_or(0, |u| u.begun_unix);
        plane.upgrade = Some(Upgrade {
            step: UpgradeStep::Asked,
            begun_unix: now.max(last.saturating_add(1)),
            copy_ino: None,
            kept_until_unix: None,
            why: None,
            copied: false,
            refused: false,
            new_stays: false,
        });
        plane.go(PlaneState::Upgrading);
        Self::put_plane_in(&txn, &plane)?;
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, entry(now, "operator", "upgrade"))?;
        txn.commit()?;
        Ok(UpgradeBegin::Begun(Box::new(plane)))
    }

    /// The project whose upgrade isn't over: a plane that failed or was revoked in the middle still
    /// has to be put back. A row that can't be read may be the one.
    fn mail_upgrade_at_work_in(txn: &impl ReadTxn) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Progress {
            state: PlaneState,
            #[serde(default)]
            upgrade: Option<Upgrade>,
        }
        for e in txn.read_table(MAILBOX_PLANE)?.iter()? {
            let (project, row) = e?;
            let row: Progress = decode(row.value())
                .with_context(|| format!("the mailbox plane of {}", project.value()))?;
            let unfinished = row.upgrade.is_some_and(|u| u.unfinished());
            if unfinished || row.state == PlaneState::Upgrading {
                return Ok(Some(project.value().to_string()));
            }
        }
        Ok(None)
    }

    /// Write the next step of the upgrade of the plane seen as `seen`, before it is taken. `None`:
    /// the plane was deleted, revoked or otherwise changed since, and nothing was written; whoever
    /// drives the upgrade takes no further step on what it knew, and reads the plane anew to undo it.
    pub fn step_mail_upgrade(
        &self,
        seen: &MailboxPlane,
        to: UpgradeMove,
    ) -> Result<Option<MailboxPlane>> {
        use UpgradeStep as S;
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(None);
        };
        let upgrading = plane.state == PlaneState::Upgrading;
        let project = plane.project_id.clone();
        let record = plane.upgrade.as_mut();
        let record = record.with_context(|| format!("{project} has no upgrade"))?;
        let from = record.step;
        let may = match to {
            UpgradeMove::Copy | UpgradeMove::Refused(_) => upgrading && from == S::Asked,
            UpgradeMove::Try { .. } => upgrading && from == S::Copying,
            UpgradeMove::Proven { .. } => upgrading && from == S::Trying,
            UpgradeMove::Back(_) => matches!(from, S::Asked | S::Copying | S::Trying),
            UpgradeMove::IsBack | UpgradeMove::Stays => from == S::Back,
        };
        ensure!(
            may,
            "the upgrade of {project} doesn't go from {from:?}, {:?}, to {to:?}",
            seen.state
        );
        let mut state = plane.state;
        let mut new_secret = false;
        match to {
            UpgradeMove::Refused(why) => {
                record.step = S::WentBack;
                record.why = Some(super::mailbox_vm::short_reason(why));
                record.refused = true;
                state = PlaneState::On;
            }
            UpgradeMove::Copy => {
                record.step = S::Copying;
                record.copied = true;
            }
            UpgradeMove::Try { copy_ino } => {
                record.step = S::Trying;
                record.copy_ino = Some(copy_ino);
                new_secret = true;
            }
            UpgradeMove::Proven { now } => {
                record.step = S::Kept;
                record.kept_until_unix = Some(now.saturating_add(UPGRADE_COPY_KEPT_SECS));
                state = PlaneState::On;
            }
            UpgradeMove::Back(why) => {
                record.step = S::Back;
                record.why = Some(super::mailbox_vm::short_reason(why));
            }
            UpgradeMove::IsBack | UpgradeMove::Stays => {
                record.step = S::WentBack;
                record.new_stays = to == UpgradeMove::Stays;
                record.copy_ino = None;
                // A revoked or failed one stays that.
                if upgrading {
                    state = PlaneState::Starting;
                }
            }
        }
        let failure = plane.failure.take();
        plane.go(state);
        if state == PlaneState::Failed {
            plane.failure = failure;
        }
        match new_secret {
            true => Self::put_plane_with_new_secret_in(&txn, &plane)?,
            false => Self::put_plane_in(&txn, &plane)?,
        }
        txn.commit()?;
        Ok(Some(plane))
    }

    /// The copy that was [`UpgradeStep::Kept`] is deleted. `false` if there is no such record, or the
    /// plane changed since `seen`.
    pub fn mail_upgrade_copy_gone(&self, seen: &MailboxPlane) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(false);
        };
        if plane.upgrade.as_ref().map(|u| u.step) != Some(UpgradeStep::Kept) {
            return Ok(false);
        }
        // Not a change of state: whoever works on the plane goes on.
        plane.upgrade = None;
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(true)
    }
}
