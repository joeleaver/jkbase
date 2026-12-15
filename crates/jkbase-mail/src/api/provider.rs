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

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::ApiState;
use super::admission::ClientId;
use super::body::{read_body, refused};
use crate::policy::PolicyError;
use crate::sns::{MAX_BODY_BYTES, SnsError, Verified, parse_ses_event};

pub(super) async fn ses(State(st): State<Arc<ApiState>>, req: Request) -> Response {
    let Some(verifier) = st.sns.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // SNS has no key to tell it apart: it shares the per-address bounds every client gets, in a
    // pool of its own so junk sends can't crowd it out.
    let client = ClientId::from_headers(req.headers());
    let mut ticket = match st.provider.enter(client.clone()) {
        Ok(t) => t,
        Err(r) => return refused(r),
    };
    let body = match read_body(req.into_body(), MAX_BODY_BYTES, &mut ticket).await {
        Ok(b) => b.concat(),
        Err(r) => return r,
    };
    let verified = match verifier
        .verify(&body, crate::now_unix(), &client.to_string())
        .await
    {
        Ok(v) => v,
        // Our side couldn't check it now (cert fetch failed or this client's fetch is throttled):
        // 503, so SNS retries.
        Err(e @ (SnsError::CertFetch(_) | SnsError::Busy)) => {
            tracing::warn!(error = %e, "SNS body deferred");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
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
                // Signed by AWS for our topic, yet not an event we can read: if SES changed its
                // format, real bounces and complaints are being lost. Loud, for the operator.
                Err(e) => {
                    tracing::error!(error = %e, %message_id, "verified SNS notification is not a readable SES event");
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
