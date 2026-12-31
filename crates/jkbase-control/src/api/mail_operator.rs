//! A platform operator setting up the mail of a project it doesn't own (docs/mail-vm.md, "Setting
//! mail up for a customer"): mail domains, the request to send, mailboxes. **Only the handlers that
//! call [`mail_setup_for`] are open to it.** What opens a mailbox or shows a letter (passwords, setup
//! links, export, held mail, mail keys) and what takes away stay with [`owns_project`], where the
//! operator's token means nothing.

use super::*;

/// For whom a mail setup call works. The caller may be somebody else, so a handler takes the tenant
/// for ownership, limits and rows from here.
pub(super) struct MailSetup {
    /// The project's owner.
    pub tenant_id: String,
    /// An operator asks, and the project isn't its own.
    pub for_another: bool,
}

/// The project's owner itself, or anybody with the operator's token. `None`: answer
/// [`project_not_found`], as for a project that isn't there. `what` is for the server's log.
pub(super) fn mail_setup_for(
    state: &AppState,
    tenant: &Tenant,
    headers: &HeaderMap,
    id: &str,
    what: &str,
) -> Option<MailSetup> {
    let owner = state.store.get_project(id).ok().flatten()?.tenant_id?;
    let for_another = owner != tenant.id;
    if for_another {
        if !state.is_admin_request(headers) {
            return None;
        }
        info!(project = %id, owner = %owner, by = %tenant.id, "operator, for the owner: {what}");
    }
    Some(MailSetup {
        tenant_id: owner,
        for_another,
    })
}
