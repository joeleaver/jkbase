//! Mail as the platform's own domain (docs/managed-mailboxes-design.md §9): the grant that lets one
//! project have mailboxes at `<platform>`, given and taken back by an operator only.
//!
//! **Whoever has mail there can write as the platform.** So the ordinary ways to a mail domain
//! never reach this one, and it hangs on one row nothing else writes: the `DOMAINS` row of
//! `<platform>` itself, of kind [`DomainKind::PlatformMail`]. One row, one holder: this project, of
//! this owner, in this incarnation ([`MailDomain::generation`]). It dies with any of the three.
//!
//! **A build from before this must not run on it** (it would take the domain's records out of DNS),
//! so the grant is a need, written with the rows ([`Store::add_need`]). Taking the grant back leaves
//! the need: harmless, and nothing removes one by itself.

use super::mail_domains::{Binding, binding_in, decode};
use super::*;
use jkbase_common::needs::PLATFORM_MAIL_DOMAIN;

/// Outcome of [`Store::grant_platform_mail_domain`].
#[derive(Debug)]
pub enum PlatformMailGrant {
    /// Given; the mail domain waits for its DNS records like any other.
    Granted(MailDomain),
    /// It already was this project's; nothing written.
    Already(MailDomain),
    /// Another project has it: take it back there first.
    HeldBy(String),
    ProjectGone,
    /// The project isn't approved for mail.
    NotApproved,
    /// Something else, or a newer binary's, is where the grant goes.
    InTheWay,
}

impl Store {
    fn platform_domain_row_in(txn: &impl ReadTxn, platform: &str) -> Result<Option<DomainRecord>> {
        let domains = txn.read_table(DOMAINS)?;
        let row = domains.get(platform)?;
        row.map(|v| decode(v.value())).transpose()
    }

    /// The platform's mail domain, if a live project holds it.
    fn platform_mail_held_in(txn: &impl ReadTxn, platform: &str) -> Result<Option<MailDomain>> {
        let mail = txn.read_table(MAIL_DOMAINS)?;
        let Some(row) = mail.get(platform)? else {
            return Ok(None);
        };
        let md: MailDomain = decode(row.value())?;
        let (domains, projects) = (txn.read_table(DOMAINS)?, txn.read_table(PROJECTS)?);
        let held = binding_in(&domains, &projects, &md)? == Binding::Platform;
        Ok(held.then_some(md))
    }

    /// Operator: let `project_id` have mail at `platform`, the platform's own domain, which the
    /// caller vouches is that. Everything is decided and written in one transaction, the need and
    /// its `needs_file` first. The caps on mail domains are for customers and don't apply.
    pub fn grant_platform_mail_domain(
        &self,
        platform: &str,
        project_id: &str,
        needs_file: &Path,
        now: u64,
    ) -> Result<PlatformMailGrant> {
        let txn = self.db.begin_write()?;
        let project: Option<Project> = {
            let projects = txn.open_table(PROJECTS)?;
            let row = projects.get(project_id)?;
            row.map(|v| decode(v.value())).transpose()?
        };
        let Some((tenant_id, generation)) =
            project.and_then(|p| Some((p.tenant_id?, p.generation?)))
        else {
            return Ok(PlatformMailGrant::ProjectGone);
        };
        if !Self::mail_approved_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
            &tenant_id,
        )? {
            return Ok(PlatformMailGrant::NotApproved);
        }
        let ours = |r: &DomainRecord| {
            r.kind == DomainKind::PlatformMail && r.status != DomainStatus::Unknown
        };
        if Self::platform_domain_row_in(&txn, platform)?.is_some_and(|r| !ours(&r)) {
            return Ok(PlatformMailGrant::InTheWay);
        }
        if let Some(md) = Self::platform_mail_held_in(&txn, platform)? {
            return Ok(if md.project_id == project_id {
                PlatformMailGrant::Already(md)
            } else {
                PlatformMailGrant::HeldBy(md.project_id)
            });
        }
        Self::add_need_in(&txn, needs_file, &PLATFORM_MAIL_DOMAIN, now)?;
        // Whatever is left there is of a project that is gone, keys and all.
        Self::drop_platform_mail_in(&txn, platform)?;
        let row = DomainRecord {
            host: platform.into(),
            project_id: project_id.into(),
            tenant_id: tenant_id.clone(),
            site: None,
            kind: DomainKind::PlatformMail,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: now,
            acme_delegation: None,
        };
        let md = MailDomain {
            domain: platform.into(),
            dom_id: auth::generate_mail_dom_id(),
            project_id: project_id.into(),
            tenant_id,
            status: MailDomainStatus::Pending,
            created_unix: now,
            verified_unix: None,
            generation: Some(generation),
        };
        txn.open_table(DOMAINS)?
            .insert(platform, serde_json::to_vec(&row)?.as_slice())?;
        txn.open_table(MAIL_DOMAINS)?
            .insert(platform, serde_json::to_vec(&md)?.as_slice())?;
        txn.open_table(MAIL_DOMAINS_BY_PROJECT)?.insert(
            format!("{project_id}:{platform}").as_str(),
            platform.as_bytes(),
        )?;
        Self::log_platform_mail_in(&txn, project_id, "platform domain granted", platform, now)?;
        txn.commit()?;
        Ok(PlatformMailGrant::Granted(md))
    }

    /// Operator: take the platform's domain back from `project_id`, keys and all. `false` if it
    /// isn't that project's. Its mailboxes there stay, and neither send nor receive.
    pub fn withdraw_platform_mail_domain(
        &self,
        platform: &str,
        project_id: &str,
        now: u64,
    ) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let row = Self::platform_domain_row_in(&txn, platform)?;
        if !row.is_some_and(|r| r.kind == DomainKind::PlatformMail && r.project_id == project_id) {
            return Ok(false);
        }
        Self::drop_platform_mail_in(&txn, platform)?;
        Self::log_platform_mail_in(&txn, project_id, "platform domain withdrawn", platform, now)?;
        txn.commit()?;
        Ok(true)
    }

    /// The platform's mail domain and so who holds it, if anybody does.
    pub fn platform_mail_holder(&self, platform: &str) -> Result<Option<MailDomain>> {
        Self::platform_mail_held_in(&self.db.begin_read()?, platform)
    }

    fn drop_platform_mail_in(txn: &redb::WriteTransaction, platform: &str) -> Result<()> {
        let md: Option<MailDomain> = {
            let mail = txn.open_table(MAIL_DOMAINS)?;
            let row = mail.get(platform)?;
            row.map(|v| decode(v.value())).transpose()?
        };
        if let Some(md) = md {
            Self::drop_mail_domain_in(txn, &md)?;
        }
        txn.open_table(DOMAINS)?.remove(platform)?;
        Ok(())
    }

    /// Teardown: the row that names `project_id` the holder. No listing of domains shows it, so
    /// what drops a project's domains one by one never meets it.
    pub(super) fn drop_platform_mail_rows_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
    ) -> Result<()> {
        let theirs = |v: &[u8]| {
            serde_json::from_slice::<DomainRecord>(v)
                .is_ok_and(|r| r.kind == DomainKind::PlatformMail && r.project_id == project_id)
        };
        txn.open_table(DOMAINS)?.retain(|_, v| !theirs(v))?;
        Ok(())
    }

    /// In the log the project's owner reads, if it has mailboxes. One that can't be read never holds
    /// up the operator, above all not in taking the domain back.
    fn log_platform_mail_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        what: &str,
        platform: &str,
        now: u64,
    ) -> Result<()> {
        let plane = match Self::plane_bound_in(txn, project_id) {
            Ok(Some(plane)) => plane,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::error!(project = %project_id, error = %e, "{what}: not in the mailbox log");
                return Ok(());
            }
        };
        let mut e = super::mailbox_plane::entry(now, "operator", what);
        e.detail = platform.into();
        Self::log_mailbox_change_in(txn, &plane.mbx_id, e)
    }
}
