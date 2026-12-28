//! How many projects a tenant has, against how many it may have
//! ([`TenantQuotaLimits::projects_max`]).
//!
//! Every project counts: running, asleep, never deployed, and deleted until its cleanup is done
//! (its VM's address slot is taken until then). [`check_in`] runs in the transaction that inserts
//! the project, and redb has one writer, so creations at once can't pass the limit together.
//! Nothing else checks it: a project that exists deploys, restarts and wakes whatever the count.

use super::txn::ReadTxn;
use super::*;

/// A tenant's projects and its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProjectUse {
    /// All that count, the ones being deleted included.
    pub count: usize,
    /// Of those, deleted ones whose cleanup isn't done.
    pub deleting: usize,
    pub max: u32,
}

/// Why [`Store::create_project`] refused: the tenant has as many projects as it may have, or more.
/// Carried inside the `anyhow::Error`; nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLimitReached {
    pub tenant_id: String,
    pub used: ProjectUse,
}

impl std::fmt::Display for ProjectLimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ProjectUse {
            count,
            deleting,
            max,
        } = self.used;
        let s = if count == 1 { "" } else { "s" };
        write!(f, "your account has {count} project{s}")?;
        if deleting > 0 {
            write!(f, " ({deleting} still being deleted)")?;
        }
        write!(
            f,
            " and its limit is {max}, so it can't create another. The projects it has keep \
             working. Delete one, or ask the platform operator to raise the limit of account {}",
            self.tenant_id
        )
    }
}

impl std::error::Error for ProjectLimitReached {}

fn use_in(txn: &impl ReadTxn, tenant_id: &str) -> Result<ProjectUse> {
    let owner = LedgerOwner::Tenant(tenant_id).key()?;
    let live = project_owners::projects_in(txn, &owner)?;
    let live = live.read.len() + live.unread.len();
    let mut deleting = 0;
    for row in txn.read_table(PROJECT_TOMBSTONES)?.iter()? {
        let tomb: ProjectTombstone = serde_json::from_slice(row?.1.value())?;
        deleting += usize::from(tomb.tenant_id.as_deref() == Some(tenant_id));
    }
    Ok(ProjectUse {
        count: live + deleting,
        deleting,
        max: quota::tenant_quota_in(txn, tenant_id)?.projects_max,
    })
}

/// Refuse ([`ProjectLimitReached`]) one more project of `tenant_id`, inside the transaction that
/// would insert it.
pub(super) fn check_in(txn: &redb::WriteTransaction, tenant_id: &str) -> Result<()> {
    let used = use_in(txn, tenant_id)?;
    if used.count < used.max as usize {
        return Ok(());
    }
    let tenant_id = tenant_id.to_string();
    Err(ProjectLimitReached { tenant_id, used }.into())
}

impl Store {
    pub fn project_use(&self, tenant_id: &str) -> Result<ProjectUse> {
        use_in(&self.db.begin_read()?, tenant_id)
    }
}
