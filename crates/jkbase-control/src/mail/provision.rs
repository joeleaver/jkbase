//! Provider provisioning (design §4(e), D11): make the delivery provider match the control store,
//! the way the DNS reconciler makes the zone match it. For every approved project: its stream's
//! provider tenant (with its configuration set), one identity per verified mail domain signing
//! with our DKIM key and using our custom MAIL FROM, associated with the tenant, and the tenant
//! paused exactly when our own gate or an admin paused the stream. Everything for a project that
//! is no longer approved is removed.
//!
//! This runs in `jkbase-server`, which holds the DKIM keys and approval state; the mail edge only
//! submits (P0-MAIL-8). Every step is recorded in [`MailProvisioned`] as soon as it succeeds, so a
//! crash or a provider error resumes where it stopped, and teardown knows what exists even after
//! the project row is gone.
//!
//! **Rotation.** A pending DKIM key is promoted by the DNS reconciler only once the provider signs
//! with it ([`Store::provider_signing_key`]); this pass switches the provider when the pending key
//! is promotion-ready (visible a negative-cache TTL), so mail is never signed with a key a resolver
//! may still deny.

use super::dkim::DkimKey;
use super::provision_personal::converge_personal;
use crate::store::{
    DkimState, MailOutbound, MailProvisioned, PlatformMailIdentity, ProvisionedIdentity,
    PublishableMailDomain, Store, provider_tenant_name,
};
use anyhow::Result;
use jkbase_common::mail_edge::Stream;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

/// Every project gets both streams' tenants (§4(l)): marketing is opt-in per message, so its
/// tenant exists from approval on and a first marketing send never waits for a pass.
///
/// `personal` isn't among them: only a project with mailboxes has it ([`super::provision_personal`]).
pub const PROVISIONED_STREAMS: [Stream; 2] = [Stream::Transactional, Stream::Marketing];
/// Periodic sweep (kicks run a pass sooner).
pub const PROVISION_EVERY: Duration = Duration::from_secs(5 * 60);

/// The provider side of [`provision_pass`]. Every call is idempotent: "ensure" succeeds when the
/// resource already exists as asked, "delete"/"dissociate" when it's already gone.
#[async_trait::async_trait]
pub trait MailProvider: Send + Sync {
    /// The provider tenant `tenant` and its configuration set of the same name exist, the set
    /// associated with the tenant, account-level suppression off on it, and its events going to
    /// our topic.
    async fn ensure_tenant(&self, tenant: &str) -> Result<()>;
    async fn delete_tenant(&self, tenant: &str) -> Result<()>;
    /// The identity `domain` exists, signs with `key` (BYODKIM, selector `key.selector`), and uses
    /// `bounce.<domain>` as its MAIL FROM. An identity that already exists (a crash mid-step, or a
    /// domain another project held) is brought to exactly this state, key included.
    async fn ensure_identity(&self, domain: &str, key: &DkimKey) -> Result<()>;
    /// Switch the identity's signing key (rotation). [`ProviderGone`] if the identity is missing.
    async fn set_signing_key(&self, domain: &str, key: &DkimKey) -> Result<()>;
    async fn associate(&self, tenant: &str, domain: &str) -> Result<()>;
    async fn dissociate(&self, tenant: &str, domain: &str) -> Result<()>;
    async fn delete_identity(&self, domain: &str) -> Result<()>;
    /// Pause or resume the tenant's sending at the provider (belt and braces with our own gate).
    /// [`ProviderGone`] if the tenant is missing.
    async fn set_paused(&self, tenant: &str, paused: bool) -> Result<()>;
    /// Whether the provider has verified the identity, its key and its MAIL FROM, so that it takes
    /// mail from it. [`ProviderGone`] if the identity is missing. Asked only for `personal`.
    async fn identity_verified(&self, domain: &str) -> Result<bool>;
}

/// A provider call found the resource it acts on missing (deleted by hand, or lost at the
/// provider): what we recorded as existing doesn't. Returned (as the error's source) by
/// `set_signing_key` and `identity_verified` for the identity and `set_paused` for the tenant; the pass then drops the
/// record so it is re-created, instead of retrying against a dead resource forever.
#[derive(Debug)]
pub struct ProviderGone;

impl std::fmt::Display for ProviderGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the provider resource is gone")
    }
}

impl std::error::Error for ProviderGone {}

pub(super) fn is_gone(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<ProviderGone>())
}

/// No provider configured (dev, capture, the on-box e2e): provisioning is recorded as if every
/// call succeeded, so the send gate's "provisioned" check holds the same way everywhere.
pub struct LocalProvider;

#[async_trait::async_trait]
impl MailProvider for LocalProvider {
    async fn ensure_tenant(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn delete_tenant(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn ensure_identity(&self, _: &str, _: &DkimKey) -> Result<()> {
        Ok(())
    }
    async fn set_signing_key(&self, _: &str, _: &DkimKey) -> Result<()> {
        Ok(())
    }
    async fn associate(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn dissociate(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn delete_identity(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn set_paused(&self, _: &str, _: bool) -> Result<()> {
        Ok(())
    }
    async fn identity_verified(&self, _: &str) -> Result<bool> {
        Ok(true)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProvisionReport {
    pub tenants_created: usize,
    pub tenants_deleted: usize,
    pub identities_created: usize,
    pub identities_removed: usize,
    pub keys_switched: usize,
    pub pause_changes: usize,
    /// Identities `personal` may send from since this pass, or no longer.
    pub personal_changes: usize,
    pub failed: usize,
}

/// What one approved project should have at the provider.
pub(super) struct Desired<'a> {
    pub(super) outbound: &'a MailOutbound,
    /// domain → its row's `dom_id` and DKIM state (verified, bound, with a key).
    pub(super) domains: BTreeMap<&'a str, (&'a str, &'a DkimState)>,
    /// Which of them is the platform's own.
    apex: Option<&'a str>,
    paused: BTreeMap<Stream, bool>,
    /// Whether `personal` is paused. Apart from the others: most projects don't have it.
    pub(super) personal_paused: bool,
    /// jkbase's confirmation identity, once the provider has it (joins the marketing tenant).
    platform: Option<&'a PlatformMailIdentity>,
    /// Some mail row couldn't be read this pass: remove no identity.
    hold_removals: bool,
}

impl Desired<'_> {
    /// Whether the app streams' tenants may send as `domain`. Behind the send gate's own check:
    /// the provider refuses an app mail as the platform's own domain too.
    fn app_sends(&self, domain: &str) -> bool {
        self.apex != Some(domain)
    }
}

/// The key the provider should sign with now: the pending key once it is promotion-ready (so the
/// DNS reconciler can promote it), else the active key.
pub fn signing_key_now(state: &DkimState, now: u64) -> &DkimKey {
    match &state.pending {
        Some(p)
            if state.retiring.is_none()
                && p.visible_since.is_some_and(|t| {
                    now >= t.saturating_add(Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS)
                }) =>
        {
            &p.key
        }
        _ => &state.active,
    }
}

pub(super) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

/// One provisioning pass. Store errors abort it; a failed provider call is logged, counted, and
/// retried next pass (the steps already done are recorded). `mailboxes`: this build runs them.
pub async fn provision_pass(
    store: &Store,
    provider: &dyn MailProvider,
    mailboxes: bool,
    now: u64,
) -> Result<ProvisionReport> {
    let mut report = ProvisionReport::default();
    let s = store.clone();
    let (approved, publishable, rows, global, platform) = blocking(move || {
        Ok((
            s.list_approved_mail_outbound()?,
            s.list_publishable_mail_domains()?,
            s.list_mail_provisioned()?,
            s.get_global_mail_outbound()?,
            s.get_platform_mail_identity()?,
        ))
    })
    .await?;
    // jkbase's confirmation identity, registered once; projects' marketing tenants join it below.
    let platform = match platform {
        Some(p) if !p.provider_ready => match provider.ensure_identity(&p.domain, &p.key).await {
            Ok(()) => {
                let (s, k) = (store.clone(), p.key.public_spki_b64.clone());
                blocking(move || s.mark_platform_mail_identity_ready(&k)).await?;
                report.identities_created += 1;
                Some(p)
            }
            Err(e) => {
                failed(&mut report, "ensure_identity", &p.domain, e);
                None
            }
        },
        Some(p) => Some(p),
        None => None,
    };
    // A mail row we couldn't read may be a domain some project still wants: remove no identity
    // this pass (creates, key switches and pauses still run).
    let hold_removals = publishable.unreadable > 0;
    if hold_removals {
        tracing::error!(
            unreadable = publishable.unreadable,
            "mail provisioning: unreadable mail rows; holding identity removals this pass"
        );
    }
    let desired = build_desired(
        &approved,
        &publishable.domains,
        global.paused.is_some(),
        platform.as_ref(),
        hold_removals,
    );
    // Domains some approved project wants: an identity is deleted at the provider only if none
    // does (a domain taken over by another project keeps its identity, re-pointed).
    let wanted: BTreeSet<&str> = desired
        .values()
        .flat_map(|d| d.domains.keys().copied())
        .collect();

    // 1. Rows of projects no longer approved: everything goes.
    for row in rows
        .iter()
        .filter(|r| !desired.contains_key(r.mail_id.as_str()))
    {
        teardown(
            store,
            provider,
            row.clone(),
            &wanted,
            hold_removals,
            &mut report,
        )
        .await?;
    }
    // 2. Approved projects.
    let mut converged = Vec::new();
    for (mail_id, d) in &desired {
        let row = rows
            .iter()
            .find(|r| r.mail_id == *mail_id)
            .cloned()
            .unwrap_or_else(|| MailProvisioned {
                mail_id: mail_id.to_string(),
                project_id: d.outbound.project_id.clone(),
                ..Default::default()
            });
        let row = converge(store, provider, row, d, &wanted, now, &mut report).await?;
        converged.push((row, d));
    }
    // 3. Then their `personal` streams, so that nothing about one holds up any app's mail.
    for (row, d) in converged {
        converge_personal(store, provider, row, d, mailboxes, now, &mut report).await?;
    }
    Ok(report)
}

fn build_desired<'a>(
    approved: &'a [MailOutbound],
    publishable: &'a [PublishableMailDomain],
    global_paused: bool,
    platform: Option<&'a PlatformMailIdentity>,
    hold_removals: bool,
) -> BTreeMap<&'a str, Desired<'a>> {
    approved
        .iter()
        .map(|o| {
            let domains = publishable
                .iter()
                .filter(|p| p.domain.project_id == o.project_id)
                .filter_map(|p| {
                    p.dkim
                        .as_ref()
                        .map(|k| (p.domain.domain.as_str(), (p.domain.dom_id.as_str(), k)))
                })
                .collect();
            let apex = publishable
                .iter()
                .find(|p| p.platform && p.domain.project_id == o.project_id)
                .map(|p| p.domain.domain.as_str());
            let paused = PROVISIONED_STREAMS
                .iter()
                .map(|s| (*s, global_paused || o.pause_for(*s).is_some()))
                .collect();
            (
                o.mail_id.as_str(),
                Desired {
                    outbound: o,
                    domains,
                    apex,
                    paused,
                    personal_paused: global_paused || o.pause_for(Stream::Personal).is_some(),
                    platform,
                    hold_removals,
                },
            )
        })
        .collect()
}

/// Record `row`.
pub(super) async fn save(store: &Store, row: &MailProvisioned) -> Result<()> {
    let (s, r) = (store.clone(), row.clone());
    blocking(move || s.put_mail_provisioned(&r)).await
}

pub(super) fn failed(report: &mut ProvisionReport, what: &str, target: &str, e: anyhow::Error) {
    report.failed += 1;
    tracing::error!(error = %e, what, target, "mail provisioning step failed");
}

/// Take `domain` off every one of the row's tenants. `false` = a call failed (logged, counted).
/// Nothing counts on it from before the first call, so after a pass that ends halfway mail waits,
/// and a project approved again meanwhile gets it back in.
async fn dissociate_all(
    store: &Store,
    provider: &dyn MailProvider,
    row: &mut MailProvisioned,
    domain: &str,
    report: &mut ProvisionReport,
) -> Result<bool> {
    if row.let_go(domain) {
        save(store, row).await?;
    }
    for stream in row.streams_to_remove() {
        let tenant = provider_tenant_name(&row.mail_id, stream);
        if let Err(e) = provider.dissociate(&tenant, domain).await {
            failed(report, "dissociate", domain, e);
            return Ok(false);
        }
    }
    Ok(true)
}

async fn remove_identity(
    store: &Store,
    provider: &dyn MailProvider,
    row: &mut MailProvisioned,
    domain: &str,
    wanted: &BTreeSet<&str>,
    report: &mut ProvisionReport,
) -> Result<bool> {
    if !dissociate_all(store, provider, row, domain, report).await? {
        return Ok(false);
    }
    if !wanted.contains(domain)
        && let Err(e) = provider.delete_identity(domain).await
    {
        failed(report, "delete_identity", domain, e);
        return Ok(false);
    }
    report.identities_removed += 1;
    Ok(true)
}

async fn teardown(
    store: &Store,
    provider: &dyn MailProvider,
    mut row: MailProvisioned,
    wanted: &BTreeSet<&str>,
    hold_removals: bool,
    report: &mut ProvisionReport,
) -> Result<()> {
    let domains: Vec<String> = row.identities.keys().cloned().collect();
    if hold_removals {
        // `wanted` can't see an unreadable row's domain, which may be another project's live
        // identity now: this row's tenants let go of every identity, but nothing is deleted, and
        // the row (identities and tenants) stays for a pass that reads every row to finish.
        for domain in &domains {
            if !dissociate_all(store, provider, &mut row, domain, report).await? {
                break;
            }
        }
        return Ok(());
    }
    for domain in domains {
        if !remove_identity(store, provider, &mut row, &domain, wanted, report).await? {
            return Ok(());
        }
        row.identities.remove(&domain);
        save(store, &row).await?;
    }
    for stream in row.streams_to_remove() {
        let tenant = provider_tenant_name(&row.mail_id, stream);
        // Not there from before it goes: a deletion that stops halfway leaves a tenant that takes
        // no mail, which a project approved again needs made anew. The entry has it deleted still.
        row.streams.retain(|s| *s != stream);
        row.provider_paused.insert(stream, true);
        if stream == Stream::Marketing {
            row.confirm_identity = None;
        }
        save(store, &row).await?;
        if let Err(e) = provider.delete_tenant(&tenant).await {
            failed(report, "delete_tenant", &tenant, e);
            return Ok(());
        }
        report.tenants_deleted += 1;
        if stream == Stream::Personal {
            row.personal = None;
        }
        row.provider_paused.remove(&stream);
        save(store, &row).await?;
    }
    let (s, id) = (store.clone(), row.mail_id.clone());
    blocking(move || s.delete_mail_provisioned(&id)).await
}

async fn converge(
    store: &Store,
    provider: &dyn MailProvider,
    mut row: MailProvisioned,
    d: &Desired<'_>,
    wanted: &BTreeSet<&str>,
    now: u64,
    report: &mut ProvisionReport,
) -> Result<MailProvisioned> {
    // Tenants first: identities are associated with them. A stream added to a project that already
    // has identities (M2b's marketing tenant) gets every one of them before it counts as there, so
    // a send on it never names an identity its tenant lacks.
    // A stream that fails here stays unrecorded and is retried next pass; the rest of the row's
    // work (pauses, key switches on the streams it has) still runs.
    'streams: for stream in PROVISIONED_STREAMS {
        if row.streams.contains(&stream) {
            continue;
        }
        let tenant = provider_tenant_name(&row.mail_id, stream);
        if let Err(e) = provider.ensure_tenant(&tenant).await {
            failed(report, "ensure_tenant", &tenant, e);
            continue;
        }
        for domain in row.identities.keys().filter(|name| d.app_sends(name)) {
            if let Err(e) = provider.associate(&tenant, domain).await {
                failed(report, "associate", domain, e);
                continue 'streams;
            }
        }
        report.tenants_created += 1;
        row.streams.push(stream);
        row.provider_paused.remove(&stream);
        save(store, &row).await?;
    }
    // jkbase's confirmation identity joins the marketing tenant (§4(l)).
    if let Some(p) = d.platform
        && row.streams.contains(&Stream::Marketing)
        && row.confirm_identity.as_deref() != Some(p.domain.as_str())
    {
        let tenant = provider_tenant_name(&row.mail_id, Stream::Marketing);
        match provider.associate(&tenant, &p.domain).await {
            Ok(()) => {
                row.confirm_identity = Some(p.domain.clone());
                row.changed.insert(Stream::Marketing, now);
                save(store, &row).await?;
            }
            Err(e) => failed(report, "associate", &p.domain, e),
        }
    }
    // Identities no longer wanted here (removed, unbound, or re-added under a new dom_id).
    let stale: Vec<String> = row
        .identities
        .iter()
        .filter(|_| !d.hold_removals)
        .filter(|(domain, id)| {
            d.domains
                .get(domain.as_str())
                .is_none_or(|(dom_id, _)| *dom_id != id.dom_id)
        })
        .map(|(domain, _)| domain.clone())
        .collect();
    for domain in stale {
        // A re-added domain (new dom_id) is still wanted: dissociate only, then re-create below.
        if !remove_identity(store, provider, &mut row, &domain, wanted, report).await? {
            continue;
        }
        row.identities.remove(&domain);
        save(store, &row).await?;
    }
    // Wanted identities: create, or switch the signing key.
    for (domain, (dom_id, state)) in &d.domains {
        let key = signing_key_now(state, now);
        let had = row.identities.get(*domain);
        let had = had.filter(|id| !id.dom_id.is_empty());
        let mut create = had.is_none();
        if let Some(id) = had {
            if id.public_spki_b64 == key.public_spki_b64 {
                continue;
            }
            match provider.set_signing_key(domain, key).await {
                Ok(()) => report.keys_switched += 1,
                // The identity is gone at the provider: forget it and create it afresh (with the
                // key it should sign with now), rather than retry a switch on nothing forever.
                Err(e) if is_gone(&e) => {
                    failed(report, "set_signing_key", domain, e);
                    row.forget_identity(domain);
                    save(store, &row).await?;
                    create = true;
                }
                Err(e) => {
                    failed(report, "set_signing_key", domain, e);
                    continue;
                }
            }
        }
        if create {
            if let Err(e) = provider.ensure_identity(domain, key).await {
                failed(report, "ensure_identity", domain, e);
                continue;
            }
            let mut ok = true;
            // `personal` takes it up later: its trouble must not keep the apps from sending.
            let app = |s: &&Stream| **s != Stream::Personal && d.app_sends(domain);
            for stream in row.streams.iter().filter(app) {
                if let Err(e) = provider
                    .associate(&provider_tenant_name(&row.mail_id, *stream), domain)
                    .await
                {
                    failed(report, "associate", domain, e);
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            report.identities_created += 1;
        }
        row.identities.insert(
            domain.to_string(),
            ProvisionedIdentity {
                dom_id: dom_id.to_string(),
                selector: key.selector,
                public_spki_b64: key.public_spki_b64.clone(),
                changed_unix: Some(now),
            },
        );
        save(store, &row).await?;
    }
    // Pause state.
    for (stream, paused) in &d.paused {
        if row.provider_paused.get(stream) == Some(paused) || !row.streams.contains(stream) {
            continue;
        }
        let tenant = provider_tenant_name(&row.mail_id, *stream);
        // Unknown from here to the answer: it may take effect though the answer is lost.
        if row.provider_paused.remove(stream).is_some() {
            save(store, &row).await?;
        }
        match provider.set_paused(&tenant, *paused).await {
            Ok(()) => {}
            // The tenant is gone at the provider: forget the stream, so the next pass re-creates
            // the tenant (and its set and associations) and then sets its pause.
            Err(e) if is_gone(&e) => {
                failed(report, "set_paused", &tenant, e);
                row.streams.retain(|s| s != stream);
                if *stream == Stream::Marketing {
                    row.confirm_identity = None;
                }
                save(store, &row).await?;
                continue;
            }
            Err(e) => {
                failed(report, "set_paused", &tenant, e);
                continue;
            }
        }
        report.pause_changes += 1;
        row.pause_confirmed(*stream, *paused, now);
        save(store, &row).await?;
    }
    Ok(row)
}

/// Run passes forever: immediately, then on a kick (at most one per
/// [`super::reconcile::KICK_MIN_INTERVAL`]) or every [`PROVISION_EVERY`]. After a pass
/// that switched a signing key, the DNS reconciler is kicked so it promotes without waiting.
pub async fn provision_loop(
    store: Store,
    provider: Arc<dyn MailProvider>,
    mailboxes: bool,
    kick: Arc<tokio::sync::Notify>,
    dns_kick: Arc<tokio::sync::Notify>,
) {
    loop {
        let started = tokio::time::Instant::now();
        match provision_pass(
            &store,
            provider.as_ref(),
            mailboxes,
            crate::auth::timestamp(),
        )
        .await
        {
            Ok(r) => {
                if r.keys_switched > 0 {
                    dns_kick.notify_one();
                }
                if r != ProvisionReport::default() {
                    tracing::info!(report = ?r, "mail provisioning pass");
                }
            }
            Err(e) => tracing::error!(error = %e, "mail provisioning pass failed"),
        }
        // Paced like the DNS reconciler: tenant-caused kicks cost one pass per interval.
        super::reconcile::until_next_pass(&kick, started, PROVISION_EVERY).await;
    }
}
