//! `POST /_provider/ses` (§4(e), P0-MAIL-9): SNS-delivered SES events.
//!
//! Authentication is [`SnsVerifier`](crate::sns::SnsVerifier)'s (our topic only, v2 signature
//! from the pinned host, fresh). Attribution and replay are the server's: this route forwards the
//! parsed event and nothing it can't vouch for.
//!
//! Statuses are chosen for SNS's retry policy, which retries a 5xx and not a 4xx: a body that
//! fails verification or parsing never will, so it gets a 4xx; a server that's down gets a 503 so
//! SNS delivers the event again later (the server's replay key makes that safe).

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::{ApiState, BODY_READ_TIMEOUT, error, read_body};
use crate::policy::PolicyError;
use crate::sns::{MAX_BODY_BYTES, Verified, parse_ses_event};

/// The global token bucket, ahead of the body read.
pub(super) async fn rate_limit(
    State(st): State<Arc<ApiState>>,
    req: Request,
    next: Next,
) -> Response {
    let ok = st.sns_bucket.lock().unwrap().take_at(Instant::now());
    if !ok {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "slow down");
    }
    next.run(req).await
}

pub(super) async fn ses(State(st): State<Arc<ApiState>>, req: Request) -> Response {
    let Some(verifier) = st.sns.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let body = match read_body(req.into_body(), MAX_BODY_BYTES, BODY_READ_TIMEOUT).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let verified = match verifier.verify(&body, crate::now_unix()).await {
        Ok(v) => v,
        Err(e) => {
            // The error names the failed check, never a field's value.
            tracing::warn!(error = %e, "SNS body refused");
            return StatusCode::FORBIDDEN.into_response();
        }
    };
    match verified {
        Verified::SubscriptionConfirmation { subscribe_url } => {
            match st.subscribe_client.get(&subscribe_url).send().await {
                Ok(r) if r.status().is_success() => {
                    tracing::info!("SNS subscription confirmed");
                    StatusCode::OK.into_response()
                }
                Ok(r) => {
                    tracing::error!(status = %r.status(), "SNS subscription confirm refused");
                    StatusCode::BAD_GATEWAY.into_response()
                }
                Err(e) => {
                    tracing::error!(error = %e, "SNS subscription confirm failed");
                    StatusCode::BAD_GATEWAY.into_response()
                }
            }
        }
        Verified::UnsubscribeConfirmation => {
            tracing::warn!("SNS topic unsubscribed this endpoint");
            StatusCode::OK.into_response()
        }
        Verified::Notification {
            message_id,
            message,
        } => {
            let ev = match parse_ses_event(&message_id, &message) {
                Ok(Some(ev)) => ev,
                Ok(None) => return StatusCode::OK.into_response(),
                Err(e) => {
                    tracing::warn!(error = %e, "SES event unreadable");
                    return StatusCode::BAD_REQUEST.into_response();
                }
            };
            // Detached, like a send: a dropped connection mustn't cancel a half-made report.
            let policy = st.policy.clone();
            let task = tokio::spawn(async move { policy.event(&ev).await });
            match task.await {
                Ok(Ok(outcome)) => {
                    tracing::info!(?outcome, "SES event reported");
                    StatusCode::OK.into_response()
                }
                Ok(Err(PolicyError::Final(status))) => {
                    tracing::error!(status, "SES event refused by the server");
                    StatusCode::BAD_REQUEST.into_response()
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "SES event report deferred to an SNS retry");
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
    }
}
