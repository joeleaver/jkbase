//! Managed mail (M2b): the owner's event outbox and the admin digest (design §4(e), §4(l)).
//!
//! The outbox is what the project's `[mail.events]` route will be sent: deliveries, hard bounces
//! and complaints per stream, and its marketing recipients' unsubscribes, Undos and re-subscribes.
//! It never shows anything of jkbase's re-subscribe confirmations (who asked, whether one was
//! sent, how it fared); only a `resubscribed` event, once the recipient ticked a box.

use super::*;
use crate::store::{MailDigestEntry, TenantMailEvent};

const EVENTS_DEFAULT: usize = 100;
const EVENTS_MAX: usize = 1000;

#[derive(Deserialize, Default)]
pub struct EventsQuery {
    /// Resume after this event's `seq`.
    #[serde(default)]
    pub after: u64,
    pub limit: Option<usize>,
}

/// `GET /projects/{id}/mail/events?after=&limit=` — oldest first.
pub(super) async fn list_mail_events(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let limit = q.limit.unwrap_or(EVENTS_DEFAULT).clamp(1, EVENTS_MAX);
    let outbound = match state.store.get_mail_outbound(&id) {
        Ok(o) => o,
        Err(e) => return internal_error(e),
    };
    let Some(o) = outbound else {
        return Json(Vec::<TenantMailEvent>::new()).into_response();
    };
    match state.store.list_tenant_mail_events(&o.mail_id, q.after, limit) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

/// `GET /mail/digest` (admin) — re-subscribe queues over 7 days behind, confirmations that drew
/// complaints or are high-volume, and bulk-on-transactional flags (§4(l)). 404 without the token.
pub(super) async fn admin_mail_digest(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.mail_admin_digest(crate::auth::timestamp()) {
        Ok(rows) => Json::<Vec<MailDigestEntry>>(rows).into_response(),
        Err(e) => internal_error(e),
    }
}
