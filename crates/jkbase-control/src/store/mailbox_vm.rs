//! Managed mailboxes: what the store knows of a plane's **VM** (docs/managed-mailboxes-design.md
//! §3.4, §3.5, §8.1): whether it may run, its memory, its disk's size, its management secret, and
//! what of it may still be on the host.
//!
//! **Recorded before it exists** (P0-MBX-HOST): everything of a mail VM on the host goes by the
//! project's name, which another customer can take later. So nothing of one is made before
//! [`Store::record_mail_vm`], a deleted plane that was recorded stays listed
//! ([`Store::mail_vms_to_remove`]) until the server says that nothing is left of it, and until then
//! no newer plane of that project may run.
//!
//! **Memory goes back late.** A plane that was never recorded gives its share back with the change
//! that stops it. Any other keeps it until the server has proof that the VM is dead
//! ([`Store::mail_vm_stopped`], [`Store::mail_vm_removed`]). A failed plane keeps it: it is still
//! enabled, and trying again must not fail for memory.

use super::mail_domains::{decode, unreadable_row};
use super::mailbox_plane::{Purged, entry, under};
use super::txn::ReadTxn;
use super::*;
use anyhow::{bail, ensure};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;

/// The password of the host's own account in one mail VM. Shown by nothing: whoever needs it says
/// [`expose`](Self::expose).
#[derive(Clone, PartialEq, Eq)]
pub struct ManagementSecret(String);

impl ManagementSecret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ManagementSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagementSecret(..)")
    }
}

/// The part of a plane's row that [`MailboxPlane`] leaves out, so that no print or answer made
/// from one can hold it.
#[derive(Deserialize)]
struct Held {
    mbx_id: String,
    #[serde(default)]
    management_secret: Option<String>,
}

/// A plane's row.
#[derive(Serialize)]
struct PlaneRow<'a> {
    #[serde(flatten)]
    plane: &'a MailboxPlane,
    management_secret: &'a str,
}

/// Outcome of [`Store::record_mail_vm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailVmRecorded {
    pub plane: MailboxPlane,
    /// Nothing of this plane was ever made here: whatever lies in its places is not its own.
    pub first: bool,
}

/// What the server may report of a plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneStep<'a> {
    /// The mail server answers.
    On,
    /// It has to come up again: a retry, or a cold boot for a larger disk.
    Starting,
    /// With a short reason, for the operator only.
    Failed(&'a str),
}

/// Memory the host has promised to mail VMs, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct MailVmMemory {
    /// All of it.
    pub reserved_mib: u64,
    /// Of that, for deleted planes whose VM isn't known to be gone.
    pub deleted_mib: u64,
}

/// A deleted or replaced plane that may have left something on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailVmLeft {
    pub mbx_id: String,
    /// Whose name its VM, disk, snapshots and image go by. Somebody else's by now, perhaps.
    pub project_id: String,
    pub deleted_unix: u64,
}

/// The size of a mail disk for mailboxes with `quotas`, in whole MiB (§3.4): half a GiB, and 1.25
/// times what is promised, so that a mailbox is full before the disk. `None`: no such number.
pub(super) fn disk_mib_for(quotas: impl IntoIterator<Item = u64>) -> Option<u64> {
    let mut sum = 0u64;
    for q in quotas {
        sum = sum.checked_add(q)?;
    }
    let bytes = sum.checked_add(sum.div_ceil(4))?;
    Some(bytes.div_ceil(1 << 20) + 512)
}

/// Host-written, but it may quote a guest.
pub(super) fn short_reason(reason: &str) -> String {
    let plain = reason.chars().filter(|c| !c.is_control());
    plain.take(200).collect()
}

/// What a plane's row says of its VM; of one that can't be read, the worst.
#[derive(Deserialize)]
pub(super) struct VmFacts {
    #[serde(default)]
    pub(super) vm_recorded: bool,
    #[serde(default)]
    pub(super) reserved_mem_mib: u32,
}

impl VmFacts {
    pub(super) fn of(project_id: &str, row: &[u8]) -> Self {
        decode(row).unwrap_or_else(|e| {
            unreadable_row("mailbox plane", project_id, &e);
            Self {
                vm_recorded: true,
                reserved_mem_mib: MAIL_VM_SHARE_MIB,
            }
        })
    }
}

impl MailboxPlane {
    /// Every change of state goes through here.
    pub(super) fn go(&mut self, state: PlaneState) {
        if state == PlaneState::On && !self.had_disk() {
            self.disk_made_unix = Some(backup_catalogue::now_unix());
        }
        self.disk_made = self.had_disk() || state == PlaneState::On;
        self.state = state;
        self.state_seq += 1;
        self.failure = None;
        let stopped = matches!(state, PlaneState::Off | PlaneState::Revoked);
        if stopped && !self.vm_recorded {
            self.reserved_mem_mib = 0;
        }
    }

    /// Whether its VM must find a disk: an empty one would take the place of lost mail in silence.
    pub fn had_disk(&self) -> bool {
        // Of a row from before `disk_made`, `on` says as much.
        self.disk_made || self.state == PlaneState::On
    }

    /// The same plane, and its state never changed in between, not even there and back.
    fn unchanged_since(&self, seen: &Self) -> bool {
        self.mbx_id == seen.mbx_id && self.state == seen.state && self.state_seq == seen.state_seq
    }
}

impl Store {
    /// Every write of a plane's row. Its secret is made with it and stays for as long as `mbx_id`.
    pub(super) fn put_plane_in(txn: &redb::WriteTransaction, plane: &MailboxPlane) -> Result<()> {
        Self::put_plane_as_in(txn, plane, false)
    }

    /// The old secret opens nothing once the VM has booted with the image that names this one.
    pub(super) fn put_plane_with_new_secret_in(
        txn: &redb::WriteTransaction,
        plane: &MailboxPlane,
    ) -> Result<()> {
        Self::put_plane_as_in(txn, plane, true)
    }

    fn put_plane_as_in(
        txn: &redb::WriteTransaction,
        plane: &MailboxPlane,
        new_secret: bool,
    ) -> Result<()> {
        // Written back, a newer binary's state would be lost.
        ensure!(
            plane.state != PlaneState::Unknown,
            "the mailboxes of {} are a newer version's",
            plane.project_id
        );
        ensure!(
            plane.state != PlaneState::On || !plane.in_upgrade(),
            "the mail server of {} is in the middle of an upgrade",
            plane.project_id
        );
        ensure!(
            plane.state != PlaneState::On || !plane.in_restore(),
            "the restored mail disk of {} isn't fit to serve yet",
            plane.project_id
        );
        let mut planes = txn.open_table(MAILBOX_PLANE)?;
        let held: Option<Held> = match planes.get(plane.project_id.as_str())? {
            Some(row) => Some(decode(row.value())?),
            None => None,
        };
        let secret = held
            .filter(|h| h.mbx_id == plane.mbx_id && !new_secret)
            .and_then(|h| h.management_secret)
            .unwrap_or_else(auth::generate_mail_management_secret);
        let row = PlaneRow {
            plane,
            management_secret: &secret,
        };
        planes.insert(
            plane.project_id.as_str(),
            serde_json::to_vec(&row)?.as_slice(),
        )?;
        Ok(())
    }

    /// The management secret of the plane `mbx_id`, for its VM's image and for signing in there.
    pub fn mail_management_secret(
        &self,
        project_id: &str,
        mbx_id: &str,
    ) -> Result<ManagementSecret> {
        let txn = self.db.begin_read()?;
        let plane = Self::plane_bound_in(&txn, project_id)?.filter(|p| p.mbx_id == mbx_id);
        ensure!(plane.is_some(), "{project_id} has no mailboxes {mbx_id}");
        let planes = txn.open_table(MAILBOX_PLANE)?;
        let row = planes.get(project_id)?.context("the plane is gone")?;
        let secret = decode::<Held>(row.value())?.management_secret;
        Ok(ManagementSecret(
            secret.context("the plane has no management secret yet")?,
        ))
    }

    pub(super) fn mail_vm_may_run_in(txn: &impl ReadTxn, project_id: &str) -> Result<MailboxPlane> {
        let plane = Self::plane_bound_in(txn, project_id)?
            .with_context(|| format!("{project_id} has no mailboxes"))?;
        match plane.state {
            PlaneState::Starting | PlaneState::On | PlaneState::Upgrading => {}
            PlaneState::Off | PlaneState::Revoked | PlaneState::Failed | PlaneState::Unknown => {
                bail!("the mailboxes of {project_id} are {:?}", plane.state)
            }
        }
        plane.upgrade_lets_run()?;
        ensure!(
            Self::mail_approved_in(
                &txn.read_table(MAIL_APPROVALS)?,
                &txn.read_table(PROJECTS)?,
                project_id,
                &plane.tenant_id,
            )?,
            "{project_id} is not approved for mail"
        );
        ensure!(
            plane.reserved_mem_mib > 0,
            "no memory is reserved for the mail VM of {project_id}"
        );
        for left in Self::mail_vms_left_in(txn, true)? {
            ensure!(
                left.project_id != project_id,
                "the mail VM of {project_id}'s earlier mailboxes {} isn't removed yet",
                left.mbx_id
            );
        }
        Ok(plane)
    }

    /// May this project's mail VM run now? Its plane if so. FAILS CLOSED: a project that is
    /// deleted, a state or a row that can't be read, anything of an earlier plane still here.
    pub fn mail_vm_may_run(&self, project_id: &str) -> Result<MailboxPlane> {
        Self::mail_vm_may_run_in(&self.db.begin_read()?, project_id)
    }

    /// Call before anything of the plane's VM is made on the host: image, disk, slot. `Err` if it
    /// may not run, or changed since `seen`: then make nothing.
    pub fn record_mail_vm(&self, seen: &MailboxPlane) -> Result<MailVmRecorded> {
        let txn = self.db.begin_write()?;
        let mut plane = Self::mail_vm_may_run_in(&txn, &seen.project_id)?;
        ensure!(
            plane.unchanged_since(seen),
            "the mailboxes of {} have changed",
            seen.project_id
        );
        let first = !plane.vm_recorded;
        if first {
            plane.vm_recorded = true;
            Self::put_plane_in(&txn, &plane)?;
            txn.commit()?;
        }
        Ok(MailVmRecorded { plane, first })
    }

    /// The plane as `seen`, or `None` if it was deleted, replaced or changed since.
    pub(super) fn plane_as_seen_in(
        txn: &impl ReadTxn,
        seen: &MailboxPlane,
    ) -> Result<Option<MailboxPlane>> {
        let plane = Self::plane_bound_in(txn, &seen.project_id)?;
        Ok(plane.filter(|p| p.unchanged_since(seen)))
    }

    /// The server's report on the plane it saw as `seen`. `None`: that plane was deleted, revoked
    /// or otherwise changed since, and nothing was written.
    pub fn step_mailbox_plane(
        &self,
        seen: &MailboxPlane,
        step: PlaneStep,
    ) -> Result<Option<MailboxPlane>> {
        use PlaneState as S;
        let (to, from): (_, &[S]) = match step {
            // An upgrade ends by its own steps only ([`Store::step_mail_upgrade`]).
            PlaneStep::On => (S::On, &[S::Starting]),
            PlaneStep::Starting => (S::Starting, &[S::On, S::Failed]),
            PlaneStep::Failed(_) => (S::Failed, &[S::Starting, S::On, S::Upgrading]),
        };
        ensure!(
            from.contains(&seen.state),
            "mailboxes don't go from {:?} to {to:?} by themselves",
            seen.state
        );
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(None);
        };
        ensure!(
            to != S::On || plane.vm_recorded,
            "the mail VM of {} was never recorded",
            plane.project_id
        );
        plane.go(to);
        if let PlaneStep::Failed(reason) = step {
            plane.failure = Some(short_reason(reason));
        }
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(Some(plane))
    }

    /// The VM of this plane, off or revoked, is PROVEN dead: its memory goes back. Its disk stays.
    /// `false` if the plane isn't in such a state, or changed since `seen`.
    pub fn mail_vm_stopped(&self, seen: &MailboxPlane) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(false);
        };
        if !matches!(plane.state, PlaneState::Off | PlaneState::Revoked) {
            return Ok(false);
        }
        plane.reserved_mem_mib = 0;
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(true)
    }

    /// Stopped with the project's mail approval, in the transaction that takes that away.
    pub(super) fn revoke_plane_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        now: u64,
    ) -> Result<()> {
        let mut plane = match Self::plane_bound_in(txn, project_id) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(()),
            // Must not save the approval. Nothing runs on such a row.
            Err(e) => {
                unreadable_row("mailbox plane", project_id, &e);
                return Ok(());
            }
        };
        match plane.state {
            // Can't be written back; without the approval it runs nothing either.
            PlaneState::Revoked | PlaneState::Unknown => return Ok(()),
            PlaneState::Off
            | PlaneState::Starting
            | PlaneState::On
            | PlaneState::Upgrading
            | PlaneState::Failed => {}
        }
        let e = entry(now, "operator", "revoke");
        Self::stop_plane_in(txn, &mut plane, PlaneState::Revoked, e)
    }

    /// Stop the plane, deleting nothing: `to` is `Off` or `Revoked`. Its VM is the keeper's to take
    /// down.
    pub(super) fn stop_plane_in(
        txn: &redb::WriteTransaction,
        plane: &mut MailboxPlane,
        to: PlaneState,
        logged: MailboxChangeEntry,
    ) -> Result<()> {
        plane.go(to);
        Self::put_plane_in(txn, plane)?;
        Self::log_mailbox_change_in(txn, &plane.mbx_id, logged)
    }

    pub(super) fn mail_vm_memory_in(txn: &impl ReadTxn) -> Result<MailVmMemory> {
        let mut sum = MailVmMemory::default();
        // Every row, its project's or not: any of them may have a VM.
        for e in txn.read_table(MAILBOX_PLANE)?.iter()? {
            let (project, row) = e?;
            let vm = VmFacts::of(project.value(), row.value());
            sum.reserved_mib += u64::from(vm.reserved_mem_mib);
        }
        for e in txn.read_table(MAILBOX_PURGED)?.iter()? {
            let (key, row) = e?;
            // A plane's; a mailbox's has a `|`.
            if !key.value().contains('|') {
                let vm = VmFacts::of(key.value(), row.value());
                sum.deleted_mib += u64::from(vm.reserved_mem_mib);
            }
        }
        sum.reserved_mib += sum.deleted_mib;
        Ok(sum)
    }

    /// For the operator.
    pub fn mail_vm_memory(&self) -> Result<MailVmMemory> {
        Self::mail_vm_memory_in(&self.db.begin_read()?)
    }

    /// A record that can't be read may be of any project's VM: `all` makes it an error, else it is
    /// left out.
    fn mail_vms_left_in(txn: &impl ReadTxn, all: bool) -> Result<Vec<MailVmLeft>> {
        let mut out = Vec::new();
        for e in txn.read_table(MAILBOX_PURGED)?.iter()? {
            let (key, row) = e?;
            if key.value().contains('|') {
                continue;
            }
            match Self::mail_vm_left(key.value(), row.value()) {
                Ok(left) => out.extend(left),
                Err(e) if all => {
                    return Err(e.context(format!("the record of mailboxes {}", key.value())));
                }
                Err(_) => {} // `mail_vm_records_readable` tells
            }
        }
        Ok(out)
    }

    fn mail_vm_left(mbx_id: &str, record: &[u8]) -> Result<Option<MailVmLeft>> {
        let p: Purged = decode(record)?;
        if !p.vm_recorded {
            return Ok(None);
        }
        Ok(Some(MailVmLeft {
            mbx_id: mbx_id.into(),
            project_id: p.project_id.context("a VM of no project")?,
            deleted_unix: p.at_unix,
        }))
    }

    /// The deleted and replaced planes whose VM, disk, snapshots and image may still be here: all
    /// that a sweep may delete. What isn't listed is no evidence, and stays. A record that can't be
    /// read isn't listed: it holds up no other's removal, only every start.
    pub fn mail_vms_to_remove(&self) -> Result<Vec<MailVmLeft>> {
        Self::mail_vms_left_in(&self.db.begin_read()?, false)
    }

    /// `Err` while the record of a deleted plane can't be read. No mail VM may start then, so none
    /// should be taken down to be started again.
    pub fn mail_vm_records_readable(&self) -> Result<()> {
        Self::mail_vms_left_in(&self.db.begin_read()?, true).map(drop)
    }

    /// The VM of the deleted plane `mbx_id` is PROVEN dead and none of its files are left: memory
    /// and the project's name are free for others. `false` if there is no such record.
    pub fn mail_vm_removed(&self, mbx_id: &str) -> Result<bool> {
        ensure!(auth::is_mailbox_id("mbx", mbx_id), "not a plane's id");
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(MAILBOX_PURGED)?;
            let mut p: Purged = match t.get(mbx_id)? {
                Some(row) => decode(row.value())?,
                None => return Ok(false),
            };
            p.vm_recorded = false;
            p.reserved_mem_mib = 0;
            t.insert(mbx_id, serde_json::to_vec(&p)?.as_slice())?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// How large the project's mail disk has to be, in MiB: for every mailbox that has a row, so
    /// deleted ones until their purge. `Err` if one can't be read: a guess could be too small.
    pub fn mail_disk_mib(&self, project_id: &str) -> Result<u64> {
        let txn = self.db.begin_read()?;
        let plane = Self::plane_bound_in(&txn, project_id)?
            .with_context(|| format!("{project_id} has no mailboxes"))?;
        let (lo, hi) = under(&plane.mbx_id);
        let quotas: Vec<u64> = txn
            .open_table(MAILBOXES)?
            .range(lo.as_str()..hi.as_str())?
            .map(|e| Ok(decode::<Mailbox>(e?.1.value())?.quota_bytes))
            .collect::<Result<_>>()?;
        disk_mib_for(quotas).context("quotas beyond any disk")
    }
}
