//! The CDN's part of the API: what an owner sees of theirs, and what the platform admin sets.
//!
//! The budget is money the platform's owner pays, so only the platform admin raises it, and only
//! they put a project on the CDN. To everybody else those routes answer 404, as a project that
//! isn't theirs does.

use super::*;
use crate::cdn::{self, CdnTrouble, Retired, retiring};
use crate::store::{CdnAlarm, CdnHold, CdnRefusal, CdnZoneState};
use axum::routing::put;
use jkbase_common::cdn::{AddCdnZones, CdnBudgetSet, SetCdnBudget, SwitchCdn};

/// Zones entered in one call: each is read at the provider first.
const ADD_AT_ONCE: usize = 100;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/projects/{id}/cdn", get(get_cdn))
        .route("/projects/{id}/cdn/budget", put(admin_set_budget))
        .route("/projects/{id}/cdn/switch", put(admin_switch))
        .route("/cdn/zones", get(admin_get_pool).post(admin_add_zones))
        .route("/cdn/zones/{id}/set-aside", post(admin_set_aside))
        .route("/cdn/resume", post(admin_resume))
}

fn error(status: StatusCode, error: impl Into<String>) -> Response {
    let error = error.into();
    (status, Json(ErrorResponse { error })).into_response()
}

fn internal(e: impl std::fmt::Display) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn not_offered() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "this server has no CDN (docs/cdn-operations.md)",
    )
}

/// `GET /projects/{id}/cdn`.
async fn get_cdn(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers)
        && let Err(e) = errors::require_project_owner(&state, &tenant, &id)
    {
        return e.into_response();
    }
    match cdn::summary(&state.store, state.cdn.is_some(), &id, auth::timestamp()) {
        Ok(Some(s)) => Json(s).into_response(),
        Ok(None) => errors::project_not_found(&id),
        Err(e) => internal(e),
    }
}

/// `PUT /projects/{id}/cdn/budget`: in force at the provider when this answers, or it says why
/// not. A budget can be set before the CDN is switched on, and on a server without one.
async fn admin_set_budget(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SetCdnBudget>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return errors::project_not_found(&id);
    }
    let (now, bytes) = (auth::timestamp(), req.bytes_per_month);
    let set = match &state.cdn {
        Some(cdn) => cdn.set_budget(&id, bytes, now).await,
        None => record_budget(&state, &id, bytes, now).map_err(CdnTrouble::from),
    };
    match set {
        Ok(Some(set)) => {
            info!(project = %id, bytes, in_force = set.in_force, "cdn budget set");
            Json(set).into_response()
        }
        Ok(None) => errors::project_not_found(&id),
        Err(e) => internal(e),
    }
}

/// With no CDN configured now.
fn record_budget(
    state: &AppState,
    id: &str,
    bytes: u64,
    now: u64,
) -> anyhow::Result<Option<CdnBudgetSet>> {
    let Some((_, used_bytes)) = cdn::set_budget(&state.store, id, bytes, now)? else {
        return Ok(None);
    };
    let problem = if state.store.cdn_zone_of(id)?.is_some() {
        Some(
            "the project has a CDN zone, and this server isn't configured to reach it: its limit \
             there is still the old one",
        )
    } else if bytes <= used_bytes && !cdn::pool(&state.store, false)?.zones.is_empty() {
        // The records may be older than the zones (P0-CDN-10).
        Some(
            "the project has no CDN zone on record, but this server isn't configured to look \
             whether one serves",
        )
    } else {
        None
    };
    Ok(Some(CdnBudgetSet {
        budget_bytes: bytes,
        used_bytes,
        in_force: problem.is_none(),
        problem: problem.map(Into::into),
    }))
}

/// `PUT /projects/{id}/cdn/switch`.
async fn admin_switch(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SwitchCdn>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return errors::project_not_found(&id);
    }
    let Some(cdn) = &state.cdn else {
        return not_offered();
    };
    let now = auth::timestamp();
    let done = match req.on {
        true => cdn.switch_on(&id, now).await,
        false => cdn.switch_off(&id, now).await.map(Ok),
    };
    match done {
        Ok(Ok(())) => match cdn::summary(&state.store, true, &id, now) {
            Ok(Some(s)) => Json(s).into_response(),
            Ok(None) => errors::project_not_found(&id),
            Err(e) => internal(e),
        },
        Ok(Err(CdnRefusal::NoProject)) => errors::project_not_found(&id),
        Ok(Err(CdnRefusal::PoolEmpty)) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            CdnRefusal::PoolEmpty.to_string(),
        ),
        Ok(Err(refusal)) => error(StatusCode::CONFLICT, refusal.to_string()),
        Err(e) => internal(e),
    }
}

/// `GET /cdn/zones`.
async fn admin_get_pool(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !state.is_admin_request(&headers) {
        return error(StatusCode::NOT_FOUND, "not found");
    }
    match cdn::pool(&state.store, state.cdn.is_some()) {
        Ok(p) => Json(p).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /cdn/zones`: all of them, or 409 with those that weren't taken; the others were.
async fn admin_add_zones(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<AddCdnZones>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return error(StatusCode::NOT_FOUND, "not found");
    }
    let Some(cdn) = &state.cdn else {
        return not_offered();
    };
    if req.zone_ids.is_empty() || req.zone_ids.len() > ADD_AT_ONCE {
        return errors::bad_request(format!("give 1 to {ADD_AT_ONCE} zone ids"));
    }
    let refused = cdn.add_zones(&req.zone_ids, auth::timestamp()).await;
    if !refused.is_empty() {
        let why: Vec<_> = refused.iter().map(|(z, w)| format!("{z}: {w}")).collect();
        let why = format!("not added, the others were: {}", why.join("; "));
        return error(StatusCode::CONFLICT, why);
    }
    match cdn::pool(&state.store, true) {
        Ok(p) => Json(p).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(serde::Deserialize)]
struct SetAside {
    /// The admin has seen that the zone serves nobody and has no hostname.
    #[serde(default)]
    checked_by_hand: bool,
}

/// `POST /cdn/zones/{id}/set-aside`: for a zone whose record is damaged. A server with a key looks
/// at the zone itself, whatever the admin says.
async fn admin_set_aside(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
    Query(q): Query<SetAside>,
    headers: HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return error(StatusCode::NOT_FOUND, "not found");
    }
    let done = match &state.cdn {
        Some(cdn) => cdn.set_aside(id, auth::timestamp()).await,
        None if q.checked_by_hand => {
            let done = state.store.cdn_set_aside_damaged(id, auth::timestamp());
            done.map_err(|e| e.to_string())
        }
        None => Err(
            "this server has no provider key, so it can't look at the zone. In the provider's \
             dashboard, switch on its block rule, set its cap to 1 byte and take its hostname off \
             (DNS first), or see that it is gone; then ask again with --checked-by-hand"
                .into(),
        ),
    };
    if let Err(why) = done {
        return error(StatusCode::CONFLICT, why);
    }
    info!(zone = id, "cdn: a zone with a damaged record was set aside");
    match cdn::pool(&state.store, state.cdn.is_some()) {
        Ok(p) => Json(p).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /cdn/resume`: act on the records again after a restore, or 409 with what is in the way.
async fn admin_resume(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !state.is_admin_request(&headers) {
        return error(StatusCode::NOT_FOUND, "not found");
    }
    let Some(cdn) = &state.cdn else {
        return not_offered();
    };
    if let Err(why) = cdn.resume(auth::timestamp()).await {
        return error(StatusCode::CONFLICT, why);
    }
    match cdn::pool(&state.store, true) {
        Ok(p) => Json(p).into_response(),
        Err(e) => internal(e),
    }
}

/// The delete's step: the id stays taken until its zone serves nothing and has none of its names.
pub(super) async fn finish_retiring(
    state: &AppState,
    id: &str,
) -> std::result::Result<Retired, String> {
    let how_far = match &state.cdn {
        Some(cdn) => cdn.finish_retiring(id, auth::timestamp()).await?,
        None => retired_without_key(state, id)?,
    };
    if how_far == Retired::Done {
        // Whose each is stands in two places, so this takes an older server's delete, or a zone of
        // nobody's. Every delete would wait for it otherwise, and nothing says it is about this one.
        let bad = (state.store.cdn_unreadable_zones()).map_err(|e| e.to_string())?;
        let unknown: Vec<u64> = (bad.iter().filter(|(_, of)| of.is_none()))
            .map(|(z, _)| *z)
            .collect();
        if !unknown.is_empty() {
            state.store.cdn_alarm(CdnAlarm::NameFreed);
            tracing::error!(project_id = %id, zones = ?unknown, "cdn: ALARM: a deleted project's \
                name is free again while the records of these zones are damaged, and whose they were \
                isn't known: look whether one answers to it (docs/cdn-operations.md, \"Damaged \
                records\")");
        }
    }
    if let Err(e) = state.store.cdn_keep_alarms() {
        tracing::error!(error = %e, "cdn: can't put the alarms on record");
    }
    Ok(how_far)
}

fn retired_without_key(state: &AppState, id: &str) -> std::result::Result<Retired, String> {
    let read = || {
        let used = !retiring(&state.store, id)?.is_empty();
        let held = matches!(state.store.cdn_hold()?, CdnHold::Restored { .. });
        let zones = if held {
            state.store.cdn_zones()?
        } else {
            Vec::new()
        };
        anyhow::Ok((used, held, zones))
    };
    let (used, held, zones) = read().map_err(|e| e.to_string())?;
    if used {
        return Err(
            "the project has a CDN zone, and this server isn't configured to reach it".into(),
        );
    }
    // No reason to keep the name: without a key nothing here could ever end that. Of the zones on
    // record, only one that is free by the copy can have become this project's since: the others are
    // somebody's for good, or parked (P0-CDN-4). So can one entered after the copy was made.
    if held && !zones.is_empty() {
        state.store.cdn_alarm(CdnAlarm::NameFreed);
        let free = zones.iter().filter(|r| r.state == CdnZoneState::Free);
        let free: Vec<_> = free.map(|r| r.zone_id).collect();
        tracing::error!(project_id = %id, ?free, "cdn: ALARM: a deleted project's name is free \
            again, and a zone may still answer to it: one of these, free by a restored copy, or one \
            entered since the copy was made. Without --cdn-key-file nobody can look \
            (docs/cdn-operations.md, \"Deleting a project\")");
    } else if held {
        tracing::warn!(project_id = %id, "cdn: a deleted project's name is free again. If this \
            server used a CDN after the restored copy was made, a zone may still answer to it \
            (docs/cdn-operations.md, \"Deleting a project\")");
    }
    Ok(Retired::Done)
}
