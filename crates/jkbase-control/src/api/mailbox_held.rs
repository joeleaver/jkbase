//! Managed mailboxes: the mail that waits for a project (docs/managed-mailboxes-design.md §8.3).
//! The rules are the store's (`store::mailbox_held_list`). Looking and deleting work while
//! mailboxes are off; having mail delivered doesn't.

use super::mailboxes::{answer, not_available, not_enabled};
use super::*;
use crate::store::{HeldAction, HeldDone, HeldPage};

#[derive(Deserialize)]
pub struct HeldQuery {
    /// Of this mailbox only, by any of its addresses.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// The last answer's `next`.
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldBody {
    pub ids: Vec<String>,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/projects/{id}/mail/held", get(list_held))
        .route("/projects/{id}/mail/held/deliver", post(deliver_held))
        .route("/projects/{id}/mail/held/delete", post(delete_held))
}

/// `GET /projects/{id}/mail/held?mailbox=&after=&limit=`: envelopes, never what is in a letter.
pub(super) async fn list_held(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(q): Query<HeldQuery>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let (store, project) = (state.store.clone(), id.clone());
    let limit = q.limit.unwrap_or(50).clamp(1, Store::HELD_AT_ONCE);
    let page = tokio::task::spawn_blocking(move || {
        let mailbox = q.mailbox.map(|m| m.trim().to_ascii_lowercase());
        let page = store.held_mail(
            &project,
            mailbox.as_deref(),
            q.after.as_deref(),
            limit,
            crate::auth::timestamp(),
        )?;
        let no_such = page.is_none() && store.mailbox_plane(&project)?.is_some();
        anyhow::Ok((page, no_such))
    });
    match page.await {
        Ok(Ok((Some(page), _))) => Json::<HeldPage>(page).into_response(),
        Ok(Ok((None, true))) => answer(StatusCode::NOT_FOUND, "no such mailbox"),
        Ok(Ok((None, false))) => not_enabled(&id),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/held/deliver`
pub(super) async fn deliver_held(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(b): Json<HeldBody>,
) -> Response {
    settle(state, tenant, id, b, HeldAction::DeliverAgain).await
}

/// `POST /projects/{id}/mail/held/delete`: for good.
pub(super) async fn delete_held(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(b): Json<HeldBody>,
) -> Response {
    settle(state, tenant, id, b, HeldAction::Delete).await
}

async fn settle(
    state: Arc<AppState>,
    tenant: Tenant,
    id: String,
    b: HeldBody,
    action: HeldAction,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    if action == HeldAction::DeliverAgain && !state.mailboxes {
        return not_available();
    }
    if b.ids.is_empty() || b.ids.len() > Store::HELD_AT_ONCE {
        return bad_request(format!("give 1 to {} letters", Store::HELD_AT_ONCE));
    }
    let (store, project) = (state.store.clone(), id.clone());
    let done = tokio::task::spawn_blocking(move || {
        let now = crate::auth::timestamp();
        store.settle_held_mail(&project, &b.ids, action, &tenant.id, now)
    });
    match done.await {
        Ok(Ok(Some(done))) => Json::<HeldDone>(done).into_response(),
        Ok(Ok(None)) => not_enabled(&id),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(e),
    }
}
