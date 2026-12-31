//! Managed mail (M1) tenant API: mail domains (`/projects/{id}/mail/domains…`) and DKIM rotation.
//! Sending keys are in `mail_keys`. Design: docs/managed-mail-design.md §4(c), §4(k).
//!
//! Every handler is owner-scoped (add, list and verify are an operator's too: [`mail_setup_for`]),
//! and another project's mail domain answers exactly like a missing one (404), so domains and ids
//! can't be probed across tenants.

use super::mail_client_setup::{check_srv, srv_records};
use super::mail_operator::mail_setup_for;
use super::*;
use crate::mail::dkim::{Selector, generate_dkim_key};
use crate::store::{
    DkimState, MailDomain, MailDomainAdd, MailDomainStatus, MailDomainWrite, Store,
};

/// One record the tenant publishes in their own zone.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TenantDnsRecord {
    pub name: String,
    #[serde(rename = "type")]
    pub rtype: &'static str,
    pub value: String,
    pub purpose: &'static str,
    pub required: bool,
}

#[derive(Serialize)]
pub struct DkimPendingResponse {
    pub selector: Selector,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible_since: Option<u64>,
    /// Earliest time the key can start signing (only once it's been seen in public DNS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promote_after: Option<u64>,
}

#[derive(Serialize)]
pub struct DkimRetiringResponse {
    pub selector: Selector,
    pub retire_at: u64,
}

/// The DKIM state a tenant may see: selectors and times, never key material.
#[derive(Serialize)]
pub struct DkimSummary {
    pub active_selector: Selector,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<DkimPendingResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retiring: Option<DkimRetiringResponse>,
}

#[derive(Serialize)]
pub struct MailDomainResponse {
    pub domain: String,
    /// `pending` | `verified` | `inactive` (its custom domain is no longer active on this project).
    pub status: &'static str,
    pub created_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_unix: Option<u64>,
    pub records: Vec<TenantDnsRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dkim: Option<DkimSummary>,
}

/// One tenant-side record as seen at verify time.
#[derive(Serialize)]
pub struct RecordCheck {
    pub name: String,
    #[serde(rename = "type")]
    pub rtype: &'static str,
    pub expected: String,
    /// `ok` | `missing` | `lookup_failed`.
    pub result: &'static str,
}

#[derive(Serialize)]
pub struct MailVerifyResponse {
    pub domain: String,
    pub status: &'static str,
    pub checks: Vec<RecordCheck>,
}

#[derive(Deserialize)]
pub struct AddMailDomainRequest {
    pub domain: String,
}

/// The records `md`'s owner publishes (design §4(c)): both DKIM selectors and the bounce domain as
/// CNAMEs into our zone, plus a recommended DMARC policy. No apex SPF (it would collide with an
/// existing one). The inbound MX (M4) is listed but never required: publishing it moves the
/// domain's mail to jkbase, which only a tenant that wants `[mail.inbound]` should do (it would
/// break a mailbox they host elsewhere).
///
/// On the platform's own domain the policy must name its subdomains apart (`sp=none`): they are the
/// customers', and a stricter one later would fall on them all.
pub fn tenant_records(state: &AppState, md: &MailDomain) -> Vec<TenantDnsRecord> {
    let guard = &state.mail.guard;
    let platform = is_platform_apex(state, &md.domain);
    let mut out: Vec<TenantDnsRecord> = Selector::ALL
        .iter()
        .map(|sel| TenantDnsRecord {
            name: format!("{sel}._domainkey.{}", md.domain),
            rtype: "CNAME",
            value: guard.dkim_name(*sel, &md.dom_id),
            purpose: "dkim",
            required: true,
        })
        .collect();
    out.push(TenantDnsRecord {
        name: format!("bounce.{}", md.domain),
        rtype: "CNAME",
        value: guard.bounce_name(&md.dom_id),
        purpose: "bounce",
        required: true,
    });
    out.push(TenantDnsRecord {
        name: format!("_dmarc.{}", md.domain),
        rtype: "TXT",
        value: if platform {
            "v=DMARC1; p=none; sp=none".into()
        } else {
            "v=DMARC1; p=none;".into()
        },
        purpose: "dmarc (recommended)",
        required: false,
    });
    out.push(TenantDnsRecord {
        name: md.domain.clone(),
        rtype: "MX",
        value: format!(
            "10 mx.{}",
            jkbase_common::routing::normalize_host(&state.platform_domain)
        ),
        purpose: if platform {
            "mail to its mailboxes"
        } else {
            "inbound mail (only with [mail.inbound])"
        },
        required: false,
    });
    out
}

fn dkim_summary(state: &DkimState) -> DkimSummary {
    DkimSummary {
        active_selector: state.active.selector,
        pending: state.pending.as_ref().map(|p| DkimPendingResponse {
            selector: p.key.selector,
            visible_since: p.visible_since,
            promote_after: p
                .visible_since
                .map(|t| t.saturating_add(Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS)),
        }),
        retiring: state.retiring.as_ref().map(|r| DkimRetiringResponse {
            selector: r.selector,
            retire_at: r.retire_at,
        }),
    }
}

fn status_str(md: &MailDomain, bound: bool) -> &'static str {
    match (bound, md.status) {
        (false, _) => "inactive",
        (true, MailDomainStatus::Pending) => "pending",
        (true, MailDomainStatus::Verified) => "verified",
        (true, MailDomainStatus::Unknown) => "inactive",
    }
}

pub(super) fn mail_domain_response(state: &AppState, md: MailDomain) -> anyhow::Result<MailDomainResponse> {
    let bound = state.store.mail_domain_binding_valid(&md)?;
    let dkim = state.store.get_dkim_state(&md.dom_id)?.map(|s| dkim_summary(&s));
    let mut records = tenant_records(state, &md);
    records.extend(srv_records(state, &md)?);
    Ok(MailDomainResponse {
        status: status_str(&md, bound),
        records,
        created_unix: md.created_unix,
        verified_unix: md.verified_unix,
        domain: md.domain,
        dkim,
    })
}

fn mail_not_found(domain: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("'{domain}' is not a mail domain of this project"),
        }),
    )
        .into_response()
}

/// `Some(answer)` when the project isn't mail-approved (or the store failed).
fn require_mail_approved(state: &AppState, id: &str) -> Option<Response> {
    match state.store.mail_approved(id) {
        Ok(true) => None,
        Ok(false) => Some(mail_not_approved(id)),
        Err(e) => Some(mail_internal(e)),
    }
}

/// A store failure: logged in full, answered generically (no internals to the tenant).
pub(super) fn mail_internal(e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "mail API store error");
    internal_error("internal error")
}

/// Generate a DKIM key off the async runtime, under the platform-wide keygen permit.
async fn keygen(state: &AppState, selector: Selector) -> anyhow::Result<crate::mail::dkim::DkimKey> {
    let _permit = state.mail.keygen_permits.acquire().await?;
    let now = auth::timestamp();
    tokio::task::spawn_blocking(move || generate_dkim_key(selector, now)).await?
}

/// `POST /projects/{id}/mail/domains` — enable mail on one of the project's verified custom domains.
/// Returns the records to publish. Nothing is published in our zone until it verifies.
pub(super) async fn add_mail_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<AddMailDomainRequest>,
) -> Response {
    let Some(owner) = mail_setup_for(&state, &tenant, &headers, &id, "add a mail domain") else {
        return project_not_found(&id);
    };
    let domain = jkbase_common::routing::normalize_host(&req.domain);
    let pd = jkbase_common::routing::normalize_host(&state.platform_domain);
    // Belt and braces: a platform name is never a Custom domain, but a mail domain under the
    // platform's own zone (above all under `m.`) must be impossible even if that ever changed.
    // jkbase's own mail zone too, wherever `--mail-dns-suffix` puts it: `unsub.{suffix}` is the
    // shared confirmation identity, which no project's teardown may ever delete.
    let ms = state.mail.guard.suffix();
    let under = |zone: &str| domain == zone || domain.ends_with(&format!(".{zone}"));
    // Nor above it: an app may send from below its mail domain, so as the platform.
    let above = pd.ends_with(&format!(".{domain}"));
    if domain.is_empty() || under(&pd) || above || under(ms) {
        return bad_request(format!("'{domain}' can't be a mail domain"));
    }
    match state.store.add_mail_domain(&domain, &id, &owner.tenant_id, auth::timestamp()) {
        Ok(MailDomainAdd::Added(md)) => {
            info!(project = %id, domain = %md.domain, dom_id = %md.dom_id, "mail domain added");
            match mail_domain_response(&state, md) {
                Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
                Err(e) => mail_internal(e),
            }
        }
        Ok(MailDomainAdd::AlreadyAdded(_)) => {
            bad_request(format!("'{domain}' is already a mail domain of this project"))
        }
        Ok(MailDomainAdd::NotEligible) => bad_request(format!(
            "'{domain}' must first be a verified custom domain of this project \
             (jkbase domain add {domain}, then jkbase domain verify {domain})"
        )),
        Ok(MailDomainAdd::ProjectGone) => project_not_found(&id),
        Ok(MailDomainAdd::NotApproved) => mail_not_approved(&id),
        Ok(MailDomainAdd::LimitReached(msg)) => conflict(msg),
        Err(e) => mail_internal(e),
    }
}

/// `GET /projects/{id}/mail/domains`.
pub(super) async fn list_mail_domains(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if mail_setup_for(&state, &tenant, &headers, &id, "list mail domains").is_none() {
        return project_not_found(&id);
    }
    let mds = match state.store.list_mail_domains(&id) {
        Ok(v) => v,
        Err(e) => return mail_internal(e),
    };
    let mut out = Vec::with_capacity(mds.len());
    for md in mds {
        match mail_domain_response(&state, md) {
            Ok(r) => out.push(r),
            Err(e) => return mail_internal(e),
        }
    }
    Json(out).into_response()
}

/// `POST /projects/{id}/mail/domains/{domain}/verify` — check the tenant's CNAMEs into our zone. On
/// the first success, mint the `jk1` DKIM key and mark the domain verified; the reconciler then
/// publishes our side. Re-running on a verified domain just reports the records.
pub(super) async fn verify_mail_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let owner = mail_setup_for(&state, &tenant, &headers, &id, "verify a mail domain");
    // Each verify is outbound DNS the tenant times, plus (once) an RSA keygen: rate-limited, also
    // for a project that isn't the caller's.
    let limited = owner.as_ref().map_or(&tenant.id, |o| &o.tenant_id);
    if !state.verify_limiter.try_take(limited) {
        return too_many("too many verifications; try again in a few seconds".into());
    }
    if owner.is_none() {
        return project_not_found(&id);
    }
    // No DNS lookups or keygen for a project that may not have mail. (Publication is gated by
    // approval on its own: this is not what keeps an unapproved domain out of DNS.)
    if let Some(r) = require_mail_approved(&state, &id) {
        return r;
    }
    let domain = jkbase_common::routing::normalize_host(&domain);
    let md = match state.store.get_project_mail_domain(&id, &domain) {
        Ok(Some(md)) => md,
        Ok(None) => return mail_not_found(&domain),
        Err(e) => return mail_internal(e),
    };
    match state.store.mail_domain_binding_valid(&md) {
        Ok(true) => {}
        Ok(false) => {
            return conflict(format!(
                "'{domain}' is no longer an active custom domain of this project"
            ));
        }
        Err(e) => return mail_internal(e),
    }
    let programs = match srv_records(&state, &md) {
        Ok(records) => records,
        Err(e) => return mail_internal(e),
    };
    let mut checks = Vec::new();
    let mut all_ok = true;
    for r in tenant_records(&state, &md).into_iter().filter(|r| r.required) {
        let result = match dns::dns_cname_is(&state, &r.name, &r.value).await {
            Ok(true) => "ok",
            Ok(false) => "missing",
            Err(e) => {
                tracing::warn!(error = %e, name = %r.name, "mail verify DNS lookup failed");
                "lookup_failed"
            }
        };
        all_ok &= result == "ok";
        checks.push(RecordCheck {
            name: r.name,
            rtype: r.rtype,
            expected: r.value,
            result,
        });
    }
    let mut status = status_str(&md, true);
    if all_ok && md.status == MailDomainStatus::Pending {
        let key = match keygen(&state, Selector::Jk1).await {
            Ok(k) => k,
            Err(e) => return mail_internal(e),
        };
        match state.store.verify_mail_domain(&md, key, auth::timestamp()) {
            Ok(MailDomainWrite::Done) => {
                info!(project = %id, domain = %domain, dom_id = %md.dom_id, "mail domain verified");
                state.mail.changed();
                status = "verified";
            }
            Ok(MailDomainWrite::Full) => return conflict(platform_full()),
            // A concurrent verify won, or the domain was removed/re-added meanwhile.
            Ok(MailDomainWrite::Stale) => {
                status = match state.store.get_project_mail_domain(&id, &domain) {
                    Ok(Some(cur)) if cur.dom_id == md.dom_id => status_str(&cur, true),
                    _ => return mail_not_found(&domain),
                };
            }
            Ok(_) => return mail_not_found(&domain),
            Err(e) => return mail_internal(e),
        }
    }
    // Mail works without these: they say nothing about the domain's status.
    checks.extend(check_srv(&state, &id, programs).await);
    Json(MailVerifyResponse {
        domain,
        status,
        checks,
    })
    .into_response()
}

/// `DELETE /projects/{id}/mail/domains/{domain}` — stop mail on the domain; its DKIM keys are
/// destroyed and our records leave DNS on the next pass. A re-add gets new record names.
pub(super) async fn remove_mail_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let domain = jkbase_common::routing::normalize_host(&domain);
    if is_platform_apex(&state, &domain) {
        return platform_domain_stays();
    }
    match state.store.remove_mail_domain(&id, &domain) {
        Ok(true) => {
            info!(project = %id, domain = %domain, "mail domain removed");
            state.mail.changed();
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => mail_not_found(&domain),
        Err(e) => mail_internal(e),
    }
}

/// `POST /projects/{id}/mail/domains/{domain}/rotate` — start a DKIM rotation to the other
/// selector. The new key signs only once it has been visible in public DNS for a negative-cache TTL
/// (the reconciler promotes it); the old one keeps answering for a week. One rotation at a time.
pub(super) async fn rotate_mail_dkim(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    if !state.verify_limiter.try_take(&tenant.id) {
        return too_many("too many requests; try again in a few seconds".into());
    }
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    if let Some(r) = require_mail_approved(&state, &id) {
        return r;
    }
    let domain = jkbase_common::routing::normalize_host(&domain);
    let md = match state.store.get_project_mail_domain(&id, &domain) {
        Ok(Some(md)) if md.status == MailDomainStatus::Verified => md,
        Ok(Some(_)) => return conflict(format!("'{domain}' isn't verified yet")),
        Ok(None) => return mail_not_found(&domain),
        Err(e) => return mail_internal(e),
    };
    // Cheap refusal before the expensive keygen; the store re-checks under the write lock.
    let next = match state.store.get_dkim_state(&md.dom_id) {
        Ok(Some(s)) if s.pending.is_none() && s.retiring.is_none() => s.active.selector.other(),
        Ok(Some(_)) => return rotation_busy(),
        Ok(None) => return mail_not_found(&domain),
        Err(e) => return mail_internal(e),
    };
    let key = match keygen(&state, next).await {
        Ok(k) => k,
        Err(e) => return mail_internal(e),
    };
    match state.store.start_dkim_rotation(&id, &domain, key) {
        Ok(MailDomainWrite::Done) => {
            info!(project = %id, domain = %domain, selector = %next, "mail DKIM rotation started");
            state.mail.changed();
            match mail_domain_response(&state, md) {
                Ok(r) => (StatusCode::ACCEPTED, Json(r)).into_response(),
                Err(e) => mail_internal(e),
            }
        }
        Ok(MailDomainWrite::Busy | MailDomainWrite::Stale) => rotation_busy(),
        Ok(MailDomainWrite::NotFound) => mail_not_found(&domain),
        // Rotation never adds a published domain; answered all the same.
        Ok(MailDomainWrite::Full) => conflict(platform_full()),
        Err(e) => mail_internal(e),
    }
}

fn platform_full() -> String {
    "the platform's mail domain capacity is full; contact support".into()
}

fn rotation_busy() -> Response {
    conflict(
        "a DKIM rotation is already in progress (a new key awaiting DNS, or the old one in its \
         grace week)"
            .into(),
    )
}
