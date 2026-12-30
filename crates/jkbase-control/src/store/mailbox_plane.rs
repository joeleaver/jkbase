//! Managed mailboxes: a project's **plane** (docs/managed-mailboxes-design.md §8.1), the one row
//! that says it has mailboxes and names their VM, beside the change log and the record of what was
//! purged. The mailboxes are in [`super::mailboxes`], who gets mail in [`super::mailbox_rcpt`].
//!
//! **Bound to the project's incarnation:** a plane counts only while the project has the tenant
//! *and* the generation it was made for, re-read in every transaction. So a project name taken
//! again, even by the same tenant, inherits no mailbox. Everything else hangs off `mbx_id`, which
//! is random and never used twice.

use super::mail_domains::decode;
use super::mail_inbound_gate::GateTables;
use super::mailbox_vm::VmFacts;
use super::txn::ReadTxn;
use super::*;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::needs::MAILBOXES as MAILBOXES_NEED;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaneState {
    /// Switched off by its owner ([`super::mailbox_off`]). Nothing is deleted.
    Off,
    /// Asked for; the VM isn't up yet.
    Starting,
    On,
    Upgrading,
    /// Stopped with the project's mail approval. Nothing is deleted.
    Revoked,
    Failed,
    /// Written by a newer binary: takes no mail (`451`), and nothing is deleted for it.
    #[serde(other)]
    Unknown,
}

impl PlaneState {
    /// Whether mail programs are told its servers' names: also while it is down for a while.
    pub fn keeps_names(self) -> bool {
        match self {
            Self::On | Self::Starting | Self::Upgrading | Self::Failed => true,
            Self::Off | Self::Revoked | Self::Unknown => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxPlane {
    /// Names the VM's data, copies and host names. Random, never re-used, safe as a DNS label.
    pub mbx_id: String,
    pub project_id: String,
    pub tenant_id: String,
    /// [`Project::generation`] when it was enabled.
    pub generation: String,
    pub state: PlaneState,
    /// Counts the changes of `state`: an answer about an earlier `starting` isn't one about this.
    #[serde(default)]
    pub state_seq: u64,
    /// Why it is `failed`. The operator's to know, not the customer's.
    #[serde(default)]
    pub failure: Option<String>,
    /// Something of its VM may be on the host ([`Store::record_mail_vm`]).
    #[serde(default)]
    pub vm_recorded: bool,
    /// It was `on` once, so there is a disk with mail. Ask [`Self::had_disk`].
    #[serde(default)]
    pub disk_made: bool,
    /// When that was: from then on a copy of it is due. `None` in rows from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_made_unix: Option<u64>,
    /// The mail server's layer; none until the VM first starts.
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub settings_version: u32,
    /// Its share of the host's budget for mail VMs; how it goes back: [`super::mailbox_vm`].
    #[serde(default)]
    pub reserved_mem_mib: u32,
    /// The VM has been down so long that new mail waits at its sender (§5.4).
    #[serde(default)]
    pub shut: bool,
    /// The host's probes hear nothing of it ([`super::mailbox_probe`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silent: Option<Silent>,
    /// The last upgrade of its mail server ([`super::mailbox_upgrade`]). Its unfinished one outlives
    /// every change of `state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<Upgrade>,
    /// The last time its disk was put back from a copy ([`super::mailbox_restore`]). An older server
    /// drops it when it writes the row: the files beside the disk then tell of the restore, and until
    /// they are asked a deletion counts from its own date again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<Restore>,
    pub max_mailboxes: usize,
    pub created_unix: u64,
}

/// Outcome of [`Store::enable_mailboxes`].
#[derive(Debug, PartialEq, Eq)]
pub enum PlaneEnable {
    Enabled(MailboxPlane),
    /// It already was; nothing written.
    Already(MailboxPlane),
    ProjectGone,
    NotApproved,
    /// The platform has no mailbox yet, and no operator asked: until then only one switches them on.
    First,
    /// The host has no memory left for another mail VM.
    NoRoom {
        reserved_mib: u64,
        budget_mib: u64,
    },
}

/// One change to a project's mailboxes. Never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxChangeEntry {
    pub at_unix: u64,
    /// A tenant's id, `operator` or `system`.
    pub who: String,
    pub what: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub detail: String,
    /// How many letters it is about; 0 if about none. More than one: `detail` tells of the last.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub count: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Something purged, for the edge's copies that are still on their way ([`Store::mailbox_purged`]).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Purged {
    pub(super) at_unix: u64,
    /// A mailbox's only: the deletion that was over.
    #[serde(default)]
    pub(super) deletion: Option<u64>,
    /// A plane's only: whose VM it was, whether something of it may still be on the host, and the
    /// memory it holds until that is known ([`super::mailbox_vm`]).
    #[serde(default)]
    pub(super) project_id: Option<String>,
    #[serde(default)]
    pub(super) vm_recorded: bool,
    #[serde(default)]
    pub(super) reserved_mem_mib: u32,
}

/// The keys of everything filed under `mbx_id`: `{mbx_id}|…`.
pub(super) fn under(mbx_id: &str) -> (String, String) {
    // `|` then `}`: the next byte.
    (format!("{mbx_id}|"), format!("{mbx_id}}}"))
}

impl Store {
    pub const DEFAULT_MAX_MAILBOXES: usize = 10;
    /// What an operator can raise it to. Every write and every `RCPT` reads all of them.
    pub const MAX_MAILBOXES_CEILING: usize = 200;
    /// Changes kept per plane, newest last.
    pub const MAILBOX_LOG_KEPT: u64 = 1000;
    /// Longer than the edge keeps any copy (§5.4).
    pub const PURGED_KEPT_SECS: u64 = 60 * 24 * 3600;

    /// The project's plane, only while it is this incarnation's.
    pub(super) fn plane_bound_in(
        txn: &impl ReadTxn,
        project_id: &str,
    ) -> Result<Option<MailboxPlane>> {
        let planes = txn.read_table(MAILBOX_PLANE)?;
        let Some(row) = planes.get(project_id)? else {
            return Ok(None);
        };
        let plane: MailboxPlane = decode(row.value())?;
        let projects = txn.read_table(PROJECTS)?;
        let Some(p) = projects.get(project_id)? else {
            return Ok(None);
        };
        let p: Project = decode(p.value())?;
        let same = p.tenant_id.as_deref() == Some(plane.tenant_id.as_str())
            && p.generation.as_deref() == Some(plane.generation.as_str());
        Ok(same.then_some(plane))
    }

    pub fn mailbox_plane(&self, project_id: &str) -> Result<Option<MailboxPlane>> {
        Self::plane_bound_in(&self.db.begin_read()?, project_id)
    }

    /// Every readable plane that is its project's, for the operator.
    pub fn list_mailbox_planes(&self) -> Result<Vec<MailboxPlane>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for e in txn.open_table(MAILBOX_PLANE)?.iter()? {
            let (k, _) = e?;
            match Self::plane_bound_in(&txn, k.value()) {
                Ok(p) => out.extend(p),
                Err(e) => super::mail_domains::unreadable_row("mailbox plane", k.value(), &e),
            }
        }
        Ok(out)
    }

    /// The plane named `mbx_id`, only while it is its project's and mail is approved for it: what a
    /// mail program's TLS name leads to. Asked with any label a stranger sends, so one that can't
    /// be an id reads nothing.
    pub fn mailbox_plane_named(&self, mbx_id: &str) -> Result<Option<MailboxPlane>> {
        Self::plane_named_in(&self.db.begin_read()?, mbx_id)
    }

    /// The `mbx_id` whose servers mail programs of `address`'s domain are told, for whoever asks. The
    /// address itself isn't looked up. Only for a verified domain: its owner then has records in
    /// public DNS that lead here, so the answer gives no customer away.
    pub fn mail_setup_plane(&self, address: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        // Its owner, approved and still bound: as at `RCPT`.
        let gate = GateTables::open(|d| txn.read_table(d))?;
        let Some((_, md)) = gate.bound(address)? else {
            return Ok(None);
        };
        if md.status != MailDomainStatus::Verified {
            return Ok(None);
        }
        let plane = Self::plane_bound_in(&txn, &md.project_id)?;
        Ok(plane.filter(|p| p.state.keeps_names()).map(|p| p.mbx_id))
    }

    pub(super) fn plane_named_in(txn: &impl ReadTxn, mbx_id: &str) -> Result<Option<MailboxPlane>> {
        let Some(plane) = Self::plane_by_id_in(txn, mbx_id)? else {
            return Ok(None);
        };
        let approved = Self::mail_approved_in(
            &txn.read_table(MAIL_APPROVALS)?,
            &txn.read_table(PROJECTS)?,
            &plane.project_id,
            &plane.tenant_id,
        )?;
        Ok(approved.then_some(plane))
    }

    /// The plane named `mbx_id` while it is its project's, approved or not.
    pub(super) fn plane_by_id_in(txn: &impl ReadTxn, mbx_id: &str) -> Result<Option<MailboxPlane>> {
        #[derive(Deserialize)]
        struct Named {
            mbx_id: String,
        }
        if !auth::is_mailbox_id("mbx", mbx_id) {
            return Ok(None);
        }
        // Closed again before it is read as its project's: a write transaction opens a table once.
        let project = {
            let mut found = None;
            for e in txn.read_table(MAILBOX_PLANE)?.iter()? {
                let (project, row) = e?;
                // One that can't be read is somebody else's trouble.
                if decode::<Named>(row.value()).is_ok_and(|n| n.mbx_id == mbx_id) {
                    found = Some(project.value().to_string());
                    break;
                }
            }
            found
        };
        let Some(project) = project else {
            return Ok(None);
        };
        Self::plane_bound_in(txn, &project)
    }

    /// Give `project_id` mailboxes, or start them again after they were off, revoked or failed.
    /// What an earlier incarnation of the project left is dropped first. The VM's memory is
    /// reserved in the same transaction, out of `budget_mib` for the whole host.
    ///
    /// Until the platform's first mailbox (the need `mailboxes`) only by an operator: what is
    /// switched on takes memory and leaves a row some older builds can't read, for a project that
    /// can't make a mailbox itself yet.
    pub fn enable_mailboxes_by(
        &self,
        project_id: &str,
        tenant_id: &str,
        operator: bool,
        budget_mib: u64,
        now: u64,
    ) -> Result<PlaneEnable> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(PlaneEnable::ProjectGone);
        }
        if !Self::mail_approved_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
            tenant_id,
        )? {
            return Ok(PlaneEnable::NotApproved);
        }
        let mut plane = match Self::plane_bound_in(&txn, project_id)? {
            Some(p) => match p.state {
                PlaneState::Unknown => return Ok(PlaneEnable::Already(p)),
                PlaneState::Starting | PlaneState::On | PlaneState::Upgrading
                    // Without memory, from before that was reserved: as if it were new.
                    if p.reserved_mem_mib > 0 =>
                {
                    return Ok(PlaneEnable::Already(p));
                }
                _ => p,
            },
            None => {
                Self::drop_plane_in(&txn, project_id, now)?;
                let generation = {
                    let projects = txn.open_table(PROJECTS)?;
                    let row = projects.get(project_id)?.context("the project is gone")?;
                    decode::<Project>(row.value())?.generation
                };
                MailboxPlane {
                    mbx_id: auth::generate_mailbox_id("mbx"),
                    project_id: project_id.into(),
                    tenant_id: tenant_id.into(),
                    generation: generation.context("the project has no generation")?,
                    state: PlaneState::Off,
                    state_seq: 0,
                    failure: None,
                    vm_recorded: false,
                    disk_made: false,
                    disk_made_unix: None,
                    layer: None,
                    settings_version: 0,
                    reserved_mem_mib: 0,
                    shut: false,
                    silent: None,
                    upgrade: None,
                    restore: None,
                    max_mailboxes: Self::kept_mailbox_limit_in(&txn, project_id)?
                        .unwrap_or(Self::DEFAULT_MAX_MAILBOXES),
                    created_unix: now,
                }
            }
        };
        if !operator && !Self::needs_in(&txn, &MAILBOXES_NEED)? {
            return Ok(PlaneEnable::First);
        }
        // What it still holds is its own.
        let more = MAIL_VM_SHARE_MIB.saturating_sub(plane.reserved_mem_mib);
        let reserved_mib = Self::mail_vm_memory_in(&txn)?.reserved_mib;
        if more > 0 && reserved_mib.saturating_add(more.into()) > budget_mib {
            return Ok(PlaneEnable::NoRoom {
                reserved_mib,
                budget_mib,
            });
        }
        plane.reserved_mem_mib += more;
        plane.go(PlaneState::Starting);
        Self::put_plane_in(&txn, &plane)?;
        let who = if operator { "operator" } else { tenant_id };
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, entry(now, who, "enable"))?;
        txn.commit()?;
        Ok(PlaneEnable::Enabled(plane))
    }

    /// Operator: how many mailboxes the project may have. `None` if it has no plane. A lower
    /// number than it has now only stops new ones.
    pub fn set_max_mailboxes(
        &self,
        project_id: &str,
        max: usize,
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        anyhow::ensure!(
            (1..=Self::MAX_MAILBOXES_CEILING).contains(&max),
            "a project can have 1 to {} mailboxes",
            Self::MAX_MAILBOXES_CEILING
        );
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        if plane.max_mailboxes != max {
            plane.max_mailboxes = max;
            Self::put_plane_in(&txn, &plane)?;
            let mut e = entry(now, "operator", "limits");
            e.detail = format!("at most {max} mailboxes");
            Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
            txn.commit()?;
        }
        Ok(Some(plane))
    }

    /// Project teardown: the plane, its mailboxes, the record of their mail, and its log. That it is
    /// gone is recorded.
    pub fn delete_mailbox_plane(&self, project_id: &str, now: u64) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let had = Self::drop_plane_in(&txn, project_id, now)?;
        txn.commit()?;
        Ok(had)
    }

    /// Whatever plane the row names, bound or not.
    pub(super) fn drop_plane_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        now: u64,
    ) -> Result<bool> {
        /// All that a teardown needs, so that a row it can't read otherwise doesn't stop it.
        #[derive(Deserialize)]
        struct Named {
            mbx_id: String,
        }
        let (plane, vm): (Named, _) = {
            let mut planes = txn.open_table(MAILBOX_PLANE)?;
            let Some(row) = planes.remove(project_id)? else {
                return Ok(false);
            };
            (decode(row.value())?, VmFacts::of(project_id, row.value()))
        };
        let (lo, hi) = under(&plane.mbx_id);
        for table in [MAILBOXES, MAILBOX_LOG] {
            txn.open_table(table)?
                .retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        }
        Self::drop_copies_in(txn, &plane.mbx_id, None)?;
        Self::drop_book_in(txn, &plane.mbx_id)?;
        Self::drop_exports_in(txn, &plane.mbx_id, None)?;
        Self::drop_server_names_in(txn, &plane.mbx_id)?;
        mail_disk_copy::retire_in(txn, project_id, &plane.mbx_id)?;
        // Its VM may run on for a while, on its disk and in its memory.
        let reserved_mem_mib = if vm.vm_recorded {
            vm.reserved_mem_mib
        } else {
            0
        };
        let purged = Purged {
            at_unix: now,
            project_id: Some(project_id.into()),
            deletion: None,
            vm_recorded: vm.vm_recorded,
            reserved_mem_mib,
        };
        Self::note_purged_in(txn, &plane.mbx_id, &purged)?;
        Ok(true)
    }

    /// Record that `key`, a plane's id or `{mbx_id}|{mailbox id}`, is gone for good. Never a
    /// project's name, which its next owner's mail would go by.
    pub(super) fn note_purged_in(
        txn: &redb::WriteTransaction,
        key: &str,
        purged: &Purged,
    ) -> Result<()> {
        let mut t = txn.open_table(MAILBOX_PURGED)?;
        t.retain(|_, v| {
            // One that can't be read is kept, and one of a VM that may still be here.
            decode::<Purged>(v).map_or(true, |p| {
                p.vm_recorded || purged.at_unix.saturating_sub(p.at_unix) <= Self::PURGED_KEPT_SECS
            })
        })?;
        let row = serde_json::to_vec(purged)?;
        t.insert(key, row.as_slice())?;
        Ok(())
    }

    /// Was this mailbox, or its whole plane, purged? What lets the edge drop a copy for it; no row
    /// and no such record means something is wrong, and the copy is kept (§5.4).
    pub fn mailbox_purged(&self, mbx_id: &str, mailbox_id: &str) -> Result<bool> {
        Self::mailbox_purged_in(&self.db.begin_read()?, mbx_id, mailbox_id)
    }

    pub(super) fn mailbox_purged_in(
        txn: &impl ReadTxn,
        mbx_id: &str,
        mailbox_id: &str,
    ) -> Result<bool> {
        let t = txn.read_table(MAILBOX_PURGED)?;
        Ok(t.get(mbx_id)?.is_some() || t.get(format!("{mbx_id}|{mailbox_id}").as_str())?.is_some())
    }

    /// The deletion this mailbox was purged for, if it was.
    pub fn purged_deletion(&self, mbx_id: &str, mailbox_id: &str) -> Result<Option<u64>> {
        let t = self.db.begin_read()?.open_table(MAILBOX_PURGED)?;
        let record = t.get(format!("{mbx_id}|{mailbox_id}").as_str())?;
        let record = record.map(|r| decode::<Purged>(r.value())).transpose()?;
        Ok(record.and_then(|p| p.deletion))
    }
}

pub(super) fn entry(now: u64, who: &str, what: &str) -> MailboxChangeEntry {
    MailboxChangeEntry {
        at_unix: now,
        who: who.into(),
        what: what.into(),
        address: String::new(),
        detail: String::new(),
        count: 0,
    }
}
