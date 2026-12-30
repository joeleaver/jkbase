//! Custom and wildcard domains: add, verify, list and remove.

use super::*;

#[derive(Serialize)]
struct DomainResponse {
    host: String,
    kind: DomainKind,
    /// A wildcard reports `pending` until BOTH ownership is verified AND (with TLS) its
    /// cert is issued — it can't serve HTTPS before then. The stored record is already
    /// Active at that point (it gates routing + issuance, exactly like a custom domain).
    status: DomainStatus,
    site: Option<String>,
    /// DNS TXT challenge the user must publish to verify a custom/wildcard domain.
    verification: Option<DomainChallenge>,
    /// Wildcards on a TLS server: the `_acme-challenge` CNAME the tenant must publish
    /// (and keep — renewals re-use it) so the platform can answer DNS-01 for them.
    acme_challenge: Option<AcmeDelegation>,
    /// HTTPS status: `active` (cert serving), `provisioning` (verified custom
    /// domain awaiting issuance), `failed` / `renewal-failed` (issuance stopped — see
    /// `tls_error`), or `None` (not applicable / unverified).
    tls: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls_error: Option<String>,
    /// Extra guidance (e.g. the name is held by another account's unverified claim).
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Serialize)]
struct DomainChallenge {
    record: String,
    value: String,
}

#[derive(Serialize)]
pub(super) struct AcmeDelegation {
    record: String,
    cname: String,
}

/// HTTPS state for a domain. Subdomains are covered by the wildcard cert;
/// custom domains get a per-host cert issued after verification; wildcards get a
/// DNS-01 cert via delegation (or none at all on a plain-HTTP server). Returns
/// `(tls, tls_error)` — see [`DomainResponse::tls`].
fn tls_state(state: &AppState, r: &DomainRecord) -> (Option<String>, Option<String>) {
    if r.status != DomainStatus::Active {
        return (None, None);
    }
    let cert = || {
        let st = state
            .cert_status
            .as_ref()
            .map(|f| f(&r.host))
            .unwrap_or(CertState::Missing);
        let why = |retry_at: Option<u64>| {
            Some(match retry_at {
                Some(t) => format!(
                    "this account's certificate order budget is used up; issuance retries automatically after {} (unix {t})",
                    fmt_unix(t)
                ),
                None => "certificate issuance failed repeatedly and was paused; fix DNS, then verify again".to_string(),
            })
        };
        match st {
            CertState::Missing => (Some("provisioning".to_string()), None),
            CertState::Issued => (Some("active".to_string()), None),
            CertState::Failed { retry_at } => (Some("failed".to_string()), why(retry_at)),
            CertState::RenewalFailed { retry_at } => {
                (Some("renewal-failed".to_string()), why(retry_at))
            }
        }
    };
    match r.kind {
        DomainKind::Subdomain => (Some("active".to_string()), None),
        DomainKind::Custom => cert(),
        DomainKind::Wildcard => match state.wildcard_support {
            WildcardSupport::Dns01 { .. } => cert(),
            _ => (None, None),
        },
        DomainKind::PlatformMail | DomainKind::Unknown => (None, None),
    }
}

pub(super) fn fmt_unix(t: u64) -> String {
    use chrono::{TimeZone, Utc};
    Utc.timestamp_opt(t as i64, 0)
        .single()
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| t.to_string())
}

/// `_acme-challenge.<base>` → `<label>.<zone>` for a wildcard on a DNS-01 server.
pub(super) fn acme_delegation(state: &AppState, r: &DomainRecord) -> Option<AcmeDelegation> {
    let (DomainKind::Wildcard, WildcardSupport::Dns01 { zone }, Some(label)) = (
        r.kind,
        &state.wildcard_support,
        r.acme_delegation.as_deref(),
    ) else {
        return None;
    };
    Some(AcmeDelegation {
        record: format!("_acme-challenge.{}", r.ownership_name()),
        cname: format!("{label}.{zone}"),
    })
}

fn domain_response(state: &AppState, r: crate::store::DomainRecord) -> DomainResponse {
    let verification = if r.kind != DomainKind::Subdomain && r.status == DomainStatus::Pending {
        Some(DomainChallenge {
            record: format!("_jkbase-challenge.{}", r.ownership_name()),
            value: r.token.clone(),
        })
    } else {
        None
    };
    let (tls, tls_error) = tls_state(state, &r);
    let not_serving = matches!(tls.as_deref(), Some("provisioning" | "failed"));
    let status = if r.kind == DomainKind::Wildcard && not_serving {
        DomainStatus::Pending
    } else {
        r.status
    };
    let acme_challenge = acme_delegation(state, &r);
    DomainResponse {
        host: r.host,
        kind: r.kind,
        status,
        site: r.site,
        verification,
        acme_challenge,
        tls,
        tls_error,
        note: None,
    }
}

pub(super) async fn list_domains(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.list_domains_for_project(&id) {
        Ok(list) => {
            let resp: Vec<DomainResponse> = list
                .into_iter()
                .map(|r| domain_response(&state, r))
                .collect();
            Json(resp).into_response()
        }
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
pub struct AddDomainRequest {
    pub domain: String,
    /// Optional site within the project this domain should serve.
    #[serde(default)]
    pub site: Option<String>,
}

pub(super) fn conflict(msg: String) -> axum::response::Response {
    (StatusCode::CONFLICT, Json(ErrorResponse { error: msg })).into_response()
}

/// Refuse a wildcard this server can't carry end-to-end.
fn wildcard_unsupported() -> axum::response::Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(ErrorResponse {
            error: "wildcard domains need an ACME DNS-01 backend, and this server's TLS has none configured".to_string(),
        }),
    )
        .into_response()
}

/// Registry keys whose Active owner must be THIS tenant for `host` to be claimed or
/// verified. A wildcard `*.B` and an exact `B` prove ownership of the same DNS node
/// (`_jkbase-challenge.B`), so they may not be split across tenants; every OTHER overlap
/// (an exact `x.B` under someone's `*.B`) is allowed and resolved by exact-wins routing.
pub(super) fn ownership_conflicts(host: &str, kind: DomainKind) -> Vec<String> {
    match kind {
        DomainKind::Wildcard => vec![
            host.strip_prefix(jkbase_common::routing::WILDCARD_PREFIX)
                .unwrap_or(host)
                .to_string(),
        ],
        DomainKind::Custom => vec![format!("{}{host}", jkbase_common::routing::WILDCARD_PREFIX)],
        DomainKind::Subdomain | DomainKind::PlatformMail | DomainKind::Unknown => Vec::new(),
    }
}

/// `Some(owner-tenant)` when another tenant holds an ACTIVE record under a conflict key.
/// Only verified records conflict: a Pending claim proves nothing, so it must not be
/// able to block (squat) the other kind of the same name.
pub(super) fn foreign_active_owner(state: &AppState, tenant_id: &str, keys: &[String]) -> Option<String> {
    keys.iter().find_map(|k| match state.store.get_domain(k) {
        Ok(Some(r)) if r.tenant_id != tenant_id && r.status == DomainStatus::Active => {
            Some(k.clone())
        }
        _ => None,
    })
}

/// A fresh claim record. Custom + wildcard start Pending (DNS-TXT proof pending);
/// platform subdomains are ours → Active. A wildcard's TXT token and ACME delegation
/// label are the tenant's deterministic claim proof for the host
/// (`auth::wildcard_claim_proof`), so they survive re-claims of an unverified name and
/// change once a verified claim is released.
pub(super) fn new_domain_record(
    state: &AppState,
    host: &str,
    kind: DomainKind,
    project_id: &str,
    tenant_id: &str,
    site: Option<String>,
) -> anyhow::Result<DomainRecord> {
    let (token, acme_delegation) = if kind == DomainKind::Wildcard {
        let (t, l) = auth::wildcard_claim_proof(
            &state.store.domain_claim_secret()?,
            tenant_id,
            host,
            state.store.claim_generation(tenant_id, host)?,
        );
        (t, Some(l))
    } else {
        (auth::generate_token(), None)
    };
    Ok(DomainRecord {
        host: host.to_string(),
        project_id: project_id.to_string(),
        tenant_id: tenant_id.to_string(),
        site,
        kind,
        status: match kind {
            DomainKind::Subdomain => DomainStatus::Active,
            DomainKind::Custom
            | DomainKind::Wildcard
            | DomainKind::PlatformMail
            | DomainKind::Unknown => DomainStatus::Pending,
        },
        token,
        created_at: auth::timestamp(),
        acme_delegation,
    })
}

/// Claim a wildcard under the anti-squat rules (see `Store::claim_wildcard`); `Some`
/// is the error response.
pub(super) fn claim_wildcard(state: &AppState, record: &DomainRecord) -> Option<axum::response::Response> {
    use crate::store::WildcardClaim;
    let host = &record.host;
    let limits = &state.wildcard_limits;
    match state
        .store
        .claim_wildcard(record, limits, auth::timestamp())
    {
        Ok(WildcardClaim::Claimed) => None,
        Ok(WildcardClaim::Replaced(prev)) => {
            info!(host = %host, previous_tenant = %prev.tenant_id,
                "took over a stale pending wildcard claim");
            None
        }
        Ok(WildcardClaim::Taken(r)) if r.project_id == record.project_id => Some(bad_request(
            format!("'{host}' is already attached to this project"),
        )),
        Ok(WildcardClaim::Taken(r)) if r.tenant_id == record.tenant_id => Some(conflict(format!(
            "'{host}' is already attached to another of your projects"
        ))),
        Ok(WildcardClaim::Taken(r)) if r.status == DomainStatus::Pending => {
            // Proof wins: hand the caller THEIR records (deterministic, so they stay valid);
            // `verify` takes the name over from the unverified claim as soon as the
            // caller's proof is in DNS. (Not persisted: nothing to squat with.)
            let mut resp = domain_response(state, record.clone());
            resp.note = Some(format!(
                "'{host}' has an unverified claim by another account. Publish these records \
                 and run verify: whoever proves DNS ownership first gets it."
            ));
            Some((StatusCode::ACCEPTED, Json(resp)).into_response())
        }
        Ok(WildcardClaim::Taken(_)) => Some(conflict(format!("'{host}' is already in use"))),
        Ok(WildcardClaim::PendingCapReached) => Some(too_many(format!(
            "at most {} unverified wildcard domains per account; verify or remove one first",
            limits.max_pending_per_tenant
        ))),
        Ok(WildcardClaim::ProjectGone) => Some(project_not_found(&record.project_id)),
        Ok(WildcardClaim::TotalCapReached) => Some(too_many(format!(
            "at most {} wildcard domains per account",
            limits.max_per_tenant
        ))),
        Err(e) => Some(internal_error(e)),
    }
}

pub(super) fn too_many(msg: String) -> axum::response::Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(ErrorResponse { error: msg }),
    )
        .into_response()
}

pub(super) async fn add_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<AddDomainRequest>,
) -> impl IntoResponse {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }

    let (host, kind) = match derive_host_key(&req.domain, &state.platform_domain) {
        Ok(v) => v,
        Err(msg) => return bad_request(msg),
    };
    if kind == DomainKind::Wildcard && state.wildcard_support == WildcardSupport::Unsupported {
        return wildcard_unsupported();
    }

    // Global uniqueness: a host owned by anyone else (or reserved) is rejected.
    // (Wildcards decide inside `claim_wildcard`'s txn: a stale foreign Pending claim
    // there is replaceable, not a conflict.)
    match state.store.get_domain(&host) {
        Ok(Some(existing)) if existing.project_id == id => {
            return bad_request(format!("'{host}' is already attached to this project"));
        }
        Ok(Some(_)) if kind != DomainKind::Wildcard => {
            return conflict(format!("'{host}' is already in use"));
        }
        Ok(_) => {}
        Err(e) => return internal_error(e),
    }
    if crate::store::host_is_reserved(&host) {
        return conflict(format!("'{host}' is a reserved name"));
    }
    // It would take the name from mail programs. Another owner's is none of the caller's business,
    // and whoever proves the DNS is theirs gets it.
    match state.store.mailbox_server_name(&host) {
        Ok(Some(l)) if l.plane.tenant_id == tenant.id => {
            return conflict(format!(
                "'{host}' is the name of your mail servers; remove it there first (jkbase mail \
                 mailboxes server-name rm {host})"
            ));
        }
        Ok(_) => {}
        Err(e) => return internal_error(e),
    }
    if let Some(other) = foreign_active_owner(&state, &tenant.id, &ownership_conflicts(&host, kind))
    {
        return conflict(format!(
            "'{host}' overlaps '{other}', which another account has verified"
        ));
    }

    let record = match new_domain_record(&state, &host, kind, &id, &tenant.id, req.site.clone()) {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let status = record.status;

    if kind == DomainKind::Wildcard {
        if let Some(resp) = claim_wildcard(&state, &record) {
            return resp;
        }
    } else {
        // Conditional on the project still being the caller's, in the claim's own txn: the
        // ownership check above is a separate read a concurrent delete can outrun.
        use crate::store::ProjectDomainClaim;
        match state.store.claim_project_domain(&record) {
            Ok(ProjectDomainClaim::Claimed) => {}
            Ok(ProjectDomainClaim::Taken) => {
                return conflict(format!("'{host}' was just claimed by someone else"));
            }
            Ok(ProjectDomainClaim::ProjectGone) => return project_not_found(&id),
            Err(e) => return internal_error(e),
        }
    }

    if record.status == DomainStatus::Active {
        activate_domain(&state, &record).await;
    }
    let _ = refresh_domain_cache(&state, &id);
    info!(project = %id, host = %host, ?status, "domain claimed");
    Json(domain_response(&state, record)).into_response()
}

pub(super) async fn verify_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, host)): Path<(String, String)>,
) -> impl IntoResponse {
    if !state.verify_limiter.try_take(&tenant.id) {
        return too_many("too many domain verifications; try again in a few seconds".into());
    }
    let host = jkbase_common::routing::normalize_host(&host);
    let row = match state.store.get_domain(&host) {
        // Not an ordinary domain, whoever asks: nothing here proves or shows it.
        Ok(Some(r)) if r.kind != DomainKind::PlatformMail => r,
        _ => return project_not_found(&host),
    };
    // `expected` is the row as read (what activation must still find); `record` is the
    // claim being proven. They differ only for a proof-wins takeover of ANOTHER tenant's
    // unverified wildcard claim: the caller proves with their own deterministic records.
    // Both branches require the caller to own `id` NOW: a claim that outlived its
    // project's deletion (an add racing the delete) must not activate onto a
    // same-slug project recreated by someone else.
    let (expected, record) = if row.project_id == id
        && row.tenant_id == tenant.id
        && owns_project(&state, &tenant, &id)
    {
        (row.clone(), row)
    } else if row.kind == DomainKind::Wildcard
        && row.status == DomainStatus::Pending
        && owns_project(&state, &tenant, &id)
    {
        match new_domain_record(&state, &host, DomainKind::Wildcard, &id, &tenant.id, None) {
            Ok(mine) => (row, mine),
            Err(e) => return internal_error(e),
        }
    } else {
        return project_not_found(&host);
    };

    // Re-arm of an Active domain whose cert isn't serving: a wildcard the cert manager
    // gave up on (DNS re-checked below first), or a custom domain still without a cert
    // (e.g. its DNS was pointed late and it's deep in backoff). Only within the tenant's
    // ACME order budget — each re-arm costs an order on the SHARED platform account.
    let cert = state.cert_status.as_ref().map(|f| f(&record.host));
    let rearm = record.status == DomainStatus::Active
        && match record.kind {
            DomainKind::Wildcard => matches!(
                cert,
                Some(CertState::Failed { .. } | CertState::RenewalFailed { .. })
            ),
            DomainKind::Custom => cert.is_some_and(|c| c != CertState::Issued),
            _ => false,
        };
    if record.status == DomainStatus::Active && !rearm {
        return Json(domain_response(&state, record)).into_response();
    }
    if rearm {
        match state
            .store
            .tenant_acme_retry_at(&tenant.id, auth::timestamp(), &state.acme_budget)
        {
            Ok(None) => {}
            Ok(Some(t)) => {
                return too_many(format!(
                    "this account's certificate order budget is used up; try again after {} (unix {t})",
                    fmt_unix(t)
                ));
            }
            Err(e) => return internal_error(e),
        }
    }

    if !(rearm && record.kind == DomainKind::Custom) {
        let proof = record.ownership_name().to_string();
        let found = match dns_txt_contains(&state, &proof, &record.token).await {
            Ok(found) => found,
            Err(e) => return dns_unavailable(&e),
        };
        if !found {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!(
                        "TXT record _jkbase-challenge.{proof} not found or doesn't match (DNS may take a few minutes to propagate)"
                    ),
                }),
            )
                .into_response();
        }
    }

    // A wildcard's cert can only come from DNS-01 through the tenant's CNAME, so demand
    // it NOW: activating without it would only spin failed ACME orders (and burn the
    // platform account's rate limits) until the tenant noticed.
    if record.kind == DomainKind::Wildcard {
        match (&state.wildcard_support, acme_delegation(&state, &record)) {
            (WildcardSupport::Unsupported, _) => return wildcard_unsupported(),
            (WildcardSupport::Dns01 { .. }, Some(d)) => {
                let delegated = match dns_cname_is(&state, &d.record, &d.cname).await {
                    Ok(delegated) => delegated,
                    Err(e) => return dns_unavailable(&e),
                };
                if !delegated {
                    return bad_request(format!(
                        "CNAME record {} -> {} not found (DNS may take a few minutes to propagate)",
                        d.record, d.cname
                    ));
                }
            }
            (WildcardSupport::Dns01 { .. }, None) => {
                return internal_error("wildcard record has no ACME delegation label");
            }
            (WildcardSupport::PlainHttp, _) => {}
        }
    }

    if rearm {
        // DNS is (back) in place → re-arm issuance (resets the backoff; the order itself
        // is still charged to the tenant's budget by the cert manager).
        if let Some(req) = &state.cert_request {
            req(record.host.clone());
        }
        info!(project = %id, host = %record.host, "domain re-verified; issuance re-armed");
        return Json(domain_response(&state, record)).into_response();
    }

    // Flip to Active and re-check cross-kind ownership in the SAME txn — and only if the
    // row is still exactly the claim we read (it may have been removed or taken over
    // while we awaited DNS). A takeover also counts against the caller's wildcard cap.
    use crate::store::Activation;
    let takeover = expected.tenant_id != record.tenant_id;
    let cap = takeover.then_some(state.wildcard_limits.max_per_tenant);
    match state.store.activate_claim(
        &expected,
        &record,
        &ownership_conflicts(&record.host, record.kind),
        cap,
    ) {
        Ok(Activation::Activated) => {}
        Ok(Activation::Conflict) => {
            return conflict(format!(
                "'{}' overlaps a name another account has verified",
                record.host
            ));
        }
        Ok(Activation::Stale) => {
            return conflict(format!(
                "'{}' changed while it was being verified (removed or re-claimed); add it again",
                record.host
            ));
        }
        Ok(Activation::OverCap) => {
            return too_many(format!(
                "at most {} wildcard domains per account",
                state.wildcard_limits.max_per_tenant
            ));
        }
        Err(e) => return internal_error(e),
    }
    if takeover {
        info!(host = %record.host, previous_tenant = %expected.tenant_id,
            "unverified wildcard claim taken over by DNS proof");
        let _ = refresh_domain_cache(&state, &expected.project_id);
    }
    let mut record = record;
    record.status = DomainStatus::Active;
    activate_domain(&state, &record).await;
    let _ = refresh_domain_cache(&state, &id);
    // Proactively request a TLS cert for the now-verified custom/wildcard domain.
    if let (DomainKind::Custom | DomainKind::Wildcard, Some(req)) =
        (record.kind, &state.cert_request)
    {
        req(record.host.clone());
    }
    info!(project = %id, host = %record.host, kind = ?record.kind, "domain verified");
    Json(domain_response(&state, record)).into_response()
}

/// Whether `host` (normalized) is the platform's own domain, which an operator alone gives and takes
/// back (docs/managed-mailboxes-design.md §9). Both ordinary removals ask, here and not in the
/// store: deleting the project goes through the store and must take it.
pub(super) fn is_platform_apex(state: &AppState, host: &str) -> bool {
    host == jkbase_common::routing::normalize_host(&state.platform_domain)
}

/// The same answer whoever asks, so it says nothing of who holds it.
pub(super) fn platform_domain_stays() -> Response {
    conflict("the platform's own domain is given and taken back by an operator only".into())
}

pub(super) async fn remove_domain(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, domain)): Path<(String, String)>,
) -> impl IntoResponse {
    let host = jkbase_common::routing::normalize_host(&domain);
    if is_platform_apex(&state, &host) {
        return platform_domain_stays();
    }
    match state.store.remove_domain_if_owned(&host, &tenant.id, &id) {
        Ok(true) => {}
        Ok(false) => return project_not_found(&host),
        Err(e) => return internal_error(e),
    }
    deactivate_host(&state, &host).await;
    let _ = refresh_domain_cache(&state, &id);
    // A mail domain rides on this custom domain: it stops being valid now (every mail read
    // re-derives the binding), and dropping the row here takes its DNS records down on the next
    // reconcile pass instead of the next GC sweep.
    match state.store.remove_mail_domain(&id, &host) {
        Ok(true) => state.mail.changed(),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, host = %host, "mail domain cascade failed; GC will retry"),
    }
    // So do the mail server names under it.
    if let Err(e) = load_server_names(&state) {
        tracing::warn!(error = %e, "mail server names not read");
    }
    info!(project = %id, host = %host, "domain removed");
    StatusCode::NO_CONTENT.into_response()
}
