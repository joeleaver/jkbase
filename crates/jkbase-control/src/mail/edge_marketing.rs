//! The marketing stream's half of the mail-edge protocol (`jkbase_common::mail_marketing`, design
//! §4(l)): the unsubscribe page and one-click POST, the mailto path, the Undo, the re-subscribe
//! form's intake, the confirmation page, and the edge's confirmation worker. Merged into
//! [`super::edge::edge_router`]; same status conventions (200 done, 409 never applies, 5xx retry).

use super::edge::{EdgeState, blocking, report};
use crate::store::ConfirmCtx;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jkbase_common::mail_marketing::*;
use std::sync::Arc;

/// Most confirmations one lease hands the edge.
const MAX_LEASE: u32 = 50;

pub(super) fn marketing_routes() -> Router<Arc<EdgeState>> {
    Router::new()
        .route(PATH_UNSUB_LOOKUP, post(lookup))
        .route(PATH_UNSUB, post(unsub))
        .route(PATH_UNSUB_UNDO, post(undo))
        .route(PATH_UNSUB_MAILTO, post(mailto))
        .route(PATH_RESUB_REQUEST, post(resub))
        .route(PATH_CONFIRM_VIEW, post(confirm_view))
        .route(PATH_CONFIRM_APPLY, post(confirm_apply))
        .route(PATH_CONFIRM_LEASE, post(lease))
        .route(PATH_CONFIRM_SUBMITTED, post(confirm_submitted))
        .route(PATH_CONFIRM_FAILED, post(confirm_failed))
}

fn json<T: serde::Serialize>(r: Result<T, Response>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn lookup(State(st): State<Arc<EdgeState>>, Json(req): Json<TokenRequest>) -> Response {
    let s = st.clone();
    json(blocking("unsub lookup", move || s.store.lookup_unsub_token(&req.token)).await)
}

async fn unsub(State(st): State<Arc<EdgeState>>, Json(req): Json<UnsubRequest>) -> Response {
    let s = st.clone();
    json(
        blocking("unsub", move || {
            s.store
                .record_unsubscribe(&req.token, req.all, req.via, (s.now)())
        })
        .await,
    )
}

/// The mailto path unsubscribes from the token's list (as the one-click POST does), and offers
/// no Undo: nobody is there to click it.
async fn mailto(State(st): State<Arc<EdgeState>>, Json(req): Json<TokenRequest>) -> Response {
    let s = st.clone();
    json(
        blocking("unsub mailto", move || {
            s.store
                .record_unsubscribe(&req.token, false, UnsubVia::Mailto, (s.now)())
        })
        .await,
    )
}

async fn undo(State(st): State<Arc<EdgeState>>, Json(req): Json<UndoRequest>) -> Response {
    let s = st.clone();
    json(
        blocking("unsub undo", move || {
            let undone = s
                .store
                .undo_unsubscribe(&req.token, &req.nonce, (s.now)())?;
            Ok(UndoResponse { undone })
        })
        .await,
    )
}

/// Always 200 with nothing in it: whether the request was queued is never told (§4(l)).
async fn resub(State(st): State<Arc<EdgeState>>, Json(req): Json<ResubRequest>) -> Response {
    let s = st.clone();
    match blocking("resub request", move || {
        s.store
            .queue_resub_request(&req.project_id, &req.address, (s.now)())
    })
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(r) => r,
    }
}

async fn confirm_view(State(st): State<Arc<EdgeState>>, Json(req): Json<TokenRequest>) -> Response {
    let s = st.clone();
    json(blocking("confirm view", move || s.store.confirm_view(&req.token, (s.now)())).await)
}

async fn confirm_apply(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<ConfirmApplyRequest>,
) -> Response {
    let s = st.clone();
    json(
        blocking("confirm apply", move || {
            s.store.confirm_apply(&req.token, &req.lift, (s.now)())
        })
        .await,
    )
}

async fn lease(State(st): State<Arc<EdgeState>>, Json(req): Json<ConfirmLeaseRequest>) -> Response {
    let s = st.clone();
    json(
        blocking("confirm lease", move || {
            let items = s.store.lease_confirmations(
                req.max.min(MAX_LEASE) as usize,
                &ConfirmCtx {
                    now: (s.now)(),
                    mail_suffix: &s.mail_suffix,
                    web_host: &s.web_host,
                },
            )?;
            Ok(ConfirmLease { items })
        })
        .await,
    )
}

async fn confirm_submitted(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<ConfirmSubmitted>,
) -> Response {
    let s = st.clone();
    match blocking("confirm submitted", move || {
        s.store
            .confirm_submitted(&req.conf_id, &req.provider_message_id, (s.now)())
    })
    .await
    {
        Ok(o) => report(o),
        Err(r) => r,
    }
}

async fn confirm_failed(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<ConfirmFailed>,
) -> Response {
    let s = st.clone();
    match blocking("confirm failed", move || {
        s.store
            .confirm_failed(&req.conf_id, req.permanent, (s.now)())
    })
    .await
    {
        Ok(o) => report(o),
        Err(r) => r,
    }
}

/// The admin digest's cadence (§4(l)): logged daily; `GET /mail/digest` answers any time.
pub const DIGEST_EVERY: std::time::Duration = std::time::Duration::from_secs(86_400);

/// Log the admin digest once a day (one warning per project with something to look at).
pub async fn digest_loop(store: crate::store::Store) {
    loop {
        tokio::time::sleep(DIGEST_EVERY).await;
        let s = store.clone();
        match tokio::task::spawn_blocking(move || s.mail_admin_digest(crate::auth::timestamp()))
            .await
        {
            Ok(Ok(rows)) => {
                for r in rows {
                    tracing::warn!(
                        project = %r.project_id,
                        queued = r.queued,
                        queue_behind_secs = ?r.queue_behind_secs,
                        confirmations_24h = r.confirmations_24h,
                        confirmation_complaints_24h = r.confirmation_complaints_24h,
                        flags = r.flags.len(),
                        "mail admin digest"
                    );
                }
            }
            Ok(Err(e)) => tracing::error!(error = %e, "mail admin digest failed"),
            Err(e) => tracing::error!(error = %e, "mail admin digest panicked"),
        }
    }
}
