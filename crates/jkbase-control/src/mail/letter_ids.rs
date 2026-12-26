//! The server side of [`jkbase_common::mail_letter_ids`]: whose message it is, its record says, and
//! only that project's pairs are looked at (`store/mail_letter_ids.rs`).

use super::edge::{EdgeState, blocking};
use crate::store::Store;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jkbase_common::mail_letter_ids::*;
use std::sync::Arc;

pub(super) fn letter_id_routes() -> Router<Arc<EdgeState>> {
    Router::new().route(PATH_LETTER_IDS, post(letter_ids))
}

async fn letter_ids(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<LetterIdsRequest>,
) -> Response {
    if req.ids.len() > MAX_LETTER_IDS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let found = blocking("letter ids", move || match &req.of {
        LetterIdsFor::Letter { send_id } => st.store.letter_ids_out(send_id, &req.ids),
        LetterIdsFor::Mailbox(m) => st.store.letter_ids_in(m, &req.ids),
    });
    match found.await {
        Ok(ids) => Json(LetterIdsResponse { ids }).into_response(),
        Err(r) => r,
    }
}

/// Remove what is too old, a little at a time ([`Store::gc_letter_ids`]).
pub(super) async fn sweep(store: &Store, now: u64) {
    let mut removed = 0;
    loop {
        let s = store.clone();
        match tokio::task::spawn_blocking(move || s.gc_letter_ids(now)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => removed += n,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "letter ids gc failed");
                break;
            }
            Err(e) => {
                tracing::error!(error = %e, "letter ids gc panicked");
                break;
            }
        }
    }
    if removed > 0 {
        tracing::info!(removed, "letter ids gc");
    }
}
