//! The `personal` stream at the provider (docs/managed-mailboxes-design.md §6): its tenant, for a
//! project with mailboxes alone. A build that doesn't run mailboxes never makes one, and neither
//! does a project whose mailboxes are off: a build from before the stream can't read a row that
//! names it. Once made it stays as long as the project may send, and is repaired whatever state its
//! mailboxes are in: letters accepted before still go. Making it anew would lift a pause of the
//! provider's own.
//!
//! An identity counts for letters only once the provider says it is verified. Before that the
//! provider refuses for good what it would take minutes later, and a letter would come back to its
//! writer for nothing. Every doubt here therefore means that letters wait.

use super::provision::{Desired, MailProvider, ProvisionReport, blocking, failed, is_gone, save};
use crate::store::{MailProvisioned, PersonalIdentity, PlaneState, Store, provider_tenant_name};
use anyhow::Result;
use jkbase_common::mail_edge::Stream;

/// How often a verified identity is asked about again: its DNS may have gone meanwhile.
pub const RECHECK_VERIFIED_SECS: u64 = 6 * 3600;

/// Whether the stream is to be made, and kept whole: for mailboxes that are on, and once `begun`
/// for any there are, as a mail server that fails mustn't cost the letters it handed over. (A first
/// making that failed counts as begun too: on record it looks like a tenant that was lost.) Without
/// a plane there is no mailbox left whose letter could go. One that can't be read changes nothing.
async fn wanted(
    store: &Store,
    project_id: &str,
    begun: bool,
    report: &mut ProvisionReport,
) -> bool {
    let (s, id) = (store.clone(), project_id.to_string());
    match blocking(move || s.mailbox_plane(&id)).await {
        Ok(plane) => plane.is_some_and(|p| {
            begun
                || matches!(
                    p.state,
                    PlaneState::Starting | PlaneState::On | PlaneState::Upgrading
                )
        }),
        Err(e) => {
            failed(report, "mailbox_plane", project_id, e);
            false
        }
    }
}

/// After the app streams' part of the pass; `row` as that left it.
pub(super) async fn converge_personal(
    store: &Store,
    provider: &dyn MailProvider,
    mut row: MailProvisioned,
    d: &Desired<'_>,
    mailboxes: bool,
    now: u64,
    report: &mut ProvisionReport,
) -> Result<()> {
    let begun = row.personal.is_some() || row.streams.contains(&Stream::Personal);
    let wanted = mailboxes && wanted(store, &d.outbound.project_id, begun, report).await;
    let tenant = provider_tenant_name(&row.mail_id, Stream::Personal);
    if !row.streams.contains(&Stream::Personal) {
        if !wanted {
            return Ok(());
        }
        // On record before it exists: a revoke after a call that failed halfway removes it.
        if row.personal.is_none() {
            row.personal = Some(Default::default());
            save(store, &row).await?;
        }
        if let Err(e) = provider.ensure_tenant(&tenant).await {
            failed(report, "ensure_tenant", &tenant, e);
            return Ok(());
        }
        report.tenants_created += 1;
        row.streams.push(Stream::Personal);
        row.provider_paused.remove(&Stream::Personal);
        save(store, &row).await?;
    }
    // The pause before anything can be sent.
    if !push_pause(
        store,
        provider,
        &mut row,
        &tenant,
        d.personal_paused,
        now,
        report,
    )
    .await?
    {
        return Ok(());
    }
    if wanted {
        associate(store, provider, &mut row, d, &tenant, report).await?;
    }
    if mailboxes {
        verify(store, provider, &mut row, d, now, report).await?;
    }
    Ok(())
}

/// `false` = the provider didn't take it, or has no such tenant.
async fn push_pause(
    store: &Store,
    provider: &dyn MailProvider,
    row: &mut MailProvisioned,
    tenant: &str,
    paused: bool,
    now: u64,
    report: &mut ProvisionReport,
) -> Result<bool> {
    if row.provider_paused.get(&Stream::Personal) == Some(&paused) {
        return Ok(true);
    }
    // Unknown from here to the answer, as for the apps' streams.
    if row.provider_paused.remove(&Stream::Personal).is_some() {
        save(store, row).await?;
    }
    if let Err(e) = provider.set_paused(tenant, paused).await {
        let gone = is_gone(&e);
        failed(report, "set_paused", tenant, e);
        if gone {
            // The next pass makes it again, and puts every identity back in.
            row.streams.retain(|s| *s != Stream::Personal);
            row.personal = Some(Default::default());
            save(store, row).await?;
        }
        return Ok(false);
    }
    report.pause_changes += 1;
    row.pause_confirmed(Stream::Personal, paused, now);
    save(store, row).await?;
    Ok(true)
}

/// The project's domains whose identity the provider has, for the domain as it is now.
fn current(row: &MailProvisioned, d: &Desired<'_>) -> Vec<(String, String)> {
    d.domains
        .iter()
        .filter(|(domain, (dom_id, _))| {
            let id = row.identities.get(**domain);
            id.is_some_and(|id| id.dom_id == *dom_id)
        })
        .map(|(domain, (dom_id, _))| (domain.to_string(), dom_id.to_string()))
        .collect()
}

async fn associate(
    store: &Store,
    provider: &dyn MailProvider,
    row: &mut MailProvisioned,
    d: &Desired<'_>,
    tenant: &str,
    report: &mut ProvisionReport,
) -> Result<()> {
    for (domain, dom_id) in current(row, d) {
        let known = row.personal.as_ref();
        let known = known.and_then(|p| p.identities.get(&domain));
        if known.is_some_and(|p| p.dom_id == dom_id) {
            continue;
        }
        if let Err(e) = provider.associate(tenant, &domain).await {
            failed(report, "associate", &domain, e);
            continue;
        }
        let new = PersonalIdentity {
            dom_id,
            ..Default::default()
        };
        let personal = row.personal.get_or_insert_default();
        personal.identities.insert(domain, new);
        save(store, row).await?;
    }
    Ok(())
}

async fn verify(
    store: &Store,
    provider: &dyn MailProvider,
    row: &mut MailProvisioned,
    d: &Desired<'_>,
    now: u64,
    report: &mut ProvisionReport,
) -> Result<()> {
    for (domain, dom_id) in current(row, d) {
        let known = row.personal.as_ref();
        let Some(known) = known.and_then(|p| p.identities.get(&domain)) else {
            continue;
        };
        let ready = row.personal_ready(&domain);
        let fresh = now.saturating_sub(known.checked_unix) < RECHECK_VERIFIED_SECS;
        if known.dom_id != dom_id || (ready && fresh) {
            continue;
        }
        match provider.identity_verified(&domain).await {
            Ok(true) => {
                row.set_personal_ready(&domain, now);
                report.personal_changes += usize::from(!ready);
            }
            Ok(false) if ready => {
                tracing::warn!(%domain, "no longer verified at the mail provider; its letters wait");
                if let Some(p) = row.personal.as_mut()
                    && let Some(id) = p.identities.get_mut(&domain)
                {
                    id.verified_spki_b64 = None;
                }
                report.personal_changes += 1;
            }
            Ok(false) => continue,
            // For every stream: the next pass makes it again.
            Err(e) if is_gone(&e) => {
                failed(report, "identity_verified", &domain, e);
                row.forget_identity(&domain);
            }
            // Not an answer: what was verified stays so.
            Err(e) => {
                failed(report, "identity_verified", &domain, e);
                continue;
            }
        }
        save(store, row).await?;
    }
    Ok(())
}
