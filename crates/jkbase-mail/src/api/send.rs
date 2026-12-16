//! `POST /v1/send` (§4(d)): bearer key → whose key → body → strict parse → server authorize →
//! durable spool → `202`.
//!
//! The order is the point. A malformed bearer never costs a store lookup. A well-formed one is
//! looked up ([`super::keygate`]) before a single body byte is read: a key that is unknown, or
//! whose project can't send now (not approved, paused, over its bandwidth), is a 401 with the body
//! unread, so nobody without a sending project can make the edge hold or parse anything. The
//! request and its body are then charged to that key's tenant as they arrive. `authorize` is still the gate (a key revoked
//! mid-upload is refused there). The server sees only what the strict parser read (one From, the
//! envelope, the final size). `202` is answered only after the spool's fsyncs (P0-MAIL-5); if
//! spooling fails the reservation goes back.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, KeyResponse, RefusalCode, Stream,
    UNSUB_HEADER_ROOM,
};
use serde_json::json;

use super::admission::{ClientId, Refused};
use super::body::{read_body, refused};
use super::{ApiState, MAX_SEND_BODY, error};
use crate::message::unsub::{body_hash, set_unsubscribe};
use crate::message::{MessageError, Prepared, SendRequest, prepare};
use crate::policy::PolicyError;
use crate::spool::SpoolError;

/// `jkmk_` + base64url of 32 bytes is 48 chars; allow headroom, refuse anything absurd.
const MAX_KEY_LEN: usize = 128;

/// The presented key, if the header is exactly `Bearer jkmk_<base64url>`.
fn bearer_key(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, key) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = key.strip_prefix("jkmk_")?;
    let ok = key.len() <= MAX_KEY_LEN
        && !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| key.to_string())
}

/// The `Message-ID` value (without brackets) of the normalised message: ours, or the tenant's
/// own where the raw parser kept a well-formed one.
fn message_id_of(bytes: &[u8]) -> Option<String> {
    let head_end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(bytes.len());
    let head = std::str::from_utf8(&bytes[..head_end]).ok()?;
    let mut lines = head.split("\r\n").peekable();
    while let Some(line) = lines.next() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.eq_ignore_ascii_case("message-id") {
            continue;
        }
        let mut v = value.trim().to_string();
        while let Some(next) = lines.next_if(|l| l.starts_with([' ', '\t'])) {
            v.push_str(next.trim());
        }
        return Some(v.trim_start_matches('<').trim_end_matches('>').to_string());
    }
    None
}

pub(super) async fn send(State(st): State<Arc<ApiState>>, req: Request) -> Response {
    let Some(key) = bearer_key(req.headers()) else {
        return error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "send needs Authorization: Bearer jkmk_…",
        );
    };
    // Everything below, until the answer, holds one of this address's request slots.
    let source = ClientId::from_headers(req.headers());
    let _slot = match st.sources.enter(source.clone()) {
        Ok(t) => t,
        Err(r) => return refused(r),
    };
    let tenant = match key_tenant(&st, source, &key).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let mut ticket = match st.sends.enter(ClientId::Tenant(tenant)) {
        Ok(t) => t,
        Err(r) => return refused(r),
    };
    let received = match read_body(req.into_body(), MAX_SEND_BODY, &mut ticket).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    // Parse budget only now that the whole body is here: a slow client never holds it.
    let Some(work) = ticket.process(received.len).await else {
        return refused(Refused::Full);
    };
    let body = received.concat();
    // Serde's message goes back to the tenant (it's their own input) but is never logged.
    let sr: SendRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                &format!("body is not a valid send request: {e}"),
            );
        }
    };
    drop(body);
    let stream = match sr.stream.as_deref() {
        None => Stream::Transactional,
        Some(s) => match Stream::parse(s) {
            Some(s) => s,
            None => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "bad_stream",
                    "stream must be \"transactional\" or \"marketing\"",
                );
            }
        },
    };
    let list = sr.list.clone();
    let msg_id = format!("msg_{}", crate::random_hex(16));
    let now = crate::now_unix();
    let prepared = match prepare(&sr, &msg_id, now) {
        Ok(p) => p,
        Err(MessageError::TooLarge) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                &MessageError::TooLarge.to_string(),
            );
        }
        Err(e @ MessageError::Invalid(_)) => {
            return error(StatusCode::BAD_REQUEST, "invalid_message", &e.to_string());
        }
    };
    drop(sr);
    // From here the work runs to completion in its own task: a client that disconnects (dropping
    // this handler) must not cancel a spool write halfway, or strand a reservation.
    // The reservations go with it: the body's copies live until the spool write is done.
    let task = tokio::spawn(async move {
        let r = accept(st, key, stream, list, msg_id, prepared, now).await;
        drop((work, ticket));
        r
    });
    match task.await {
        Ok(r) => r,
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        ),
    }
}

/// The tenant `key` sends for: from the cache, or asked of the server in this source's turn. A
/// key that can't send is the 401 the send answers, before its body is read.
async fn key_tenant(st: &ApiState, source: ClientId, key: &str) -> Result<String, Response> {
    if let Some(t) = st.known_keys.tenant(key) {
        return Ok(t);
    }
    let turn = st.keys.turn(source).await.map_err(refused)?;
    let answer = st.policy.key(key).await;
    drop(turn);
    match answer {
        Ok(KeyResponse::Known { tenant_id, .. }) => {
            st.known_keys.learn(key, &tenant_id);
            Ok(tenant_id)
        }
        Ok(KeyResponse::Unknown) => Err(unknown_key()),
        Err(e) => {
            tracing::error!(error = %e, "mail key lookup failed");
            Err(unavailable())
        }
    }
}

fn unknown_key() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "unknown or revoked mail key, or its project can't send mail now (not approved, paused, \
         or over its bandwidth quota)",
    )
}

fn unavailable() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "mail is temporarily unavailable; try again",
    )
}

async fn accept(
    st: Arc<ApiState>,
    key: String,
    stream: Stream,
    list: Option<String>,
    msg_id: String,
    mut prepared: Prepared,
    now: u64,
) -> Response {
    // A marketing message grows by jkbase's unsubscribe headers (at most UNSUB_HEADER_ROOM), so
    // the size the caps judge is the size that will be sent.
    let marketing = stream == Stream::Marketing;
    let size = prepared.bytes.len() as u64 + if marketing { UNSUB_HEADER_ROOM } else { 0 };
    let areq = AuthorizeRequest {
        key_secret: key,
        stream,
        from: prepared.from.clone(),
        sender: prepared.sender.clone(),
        recipients: prepared.recipients.clone(),
        size,
        list,
        body_hash: (!marketing).then(|| body_hash(&prepared.bytes)),
    };
    let auth: Authorization = match st.policy.authorize(&areq).await {
        Ok(AuthorizeResponse::Authorized(a)) => a,
        Ok(AuthorizeResponse::Refused(r)) => {
            // The key may not be able to send at all now (a bandwidth block is refused as a
            // rate limit): its next send asks the server again, and gets the 401 before its body
            // if so. A cap that clears in seconds only costs that send a key lookup.
            if matches!(
                r.code,
                RefusalCode::Unauthorized
                    | RefusalCode::NotApproved
                    | RefusalCode::Paused
                    | RefusalCode::RateLimited
            ) {
                st.known_keys.forget(&areq.key_secret);
            }
            let status =
                StatusCode::from_u16(r.code.http_status()).unwrap_or(StatusCode::FORBIDDEN);
            let code = serde_json::to_value(r.code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            tracing::info!(code = %code, "mail send refused by policy");
            return error(status, &code, &r.message);
        }
        Err(e) => {
            tracing::error!(error = %e, "mail authorize failed");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "mail is temporarily unavailable; try again",
            );
        }
    };
    // P0-MAIL-11: every marketing message carries jkbase's unsubscribe headers, or isn't sent.
    if marketing {
        let with = auth
            .unsubscribe
            .as_ref()
            .and_then(|h| set_unsubscribe(&prepared.bytes, h).filter(|b| b.len() as u64 <= size));
        let Some(bytes) = with else {
            tracing::error!(send_id = %auth.send_id, "marketing send authorized without usable unsubscribe headers");
            release(&st, &auth.send_id).await;
            return unavailable();
        };
        prepared.bytes = bytes;
    }
    let message_id = message_id_of(&prepared.bytes).unwrap_or_else(|| msg_id.clone());
    let res = st
        .spool
        .accept(
            &auth,
            &msg_id,
            &prepared.from,
            &prepared.recipients,
            prepared.bytes,
            now,
        )
        .await;
    match res {
        Ok(()) => {
            st.wake.notify_one();
            tracing::info!(send_id = %auth.send_id, project = %auth.project_id, "mail spooled");
            (
                StatusCode::ACCEPTED,
                axum::Json(json!({ "id": auth.send_id, "message_id": message_id })),
            )
                .into_response()
        }
        Err(SpoolError::OverCap) => {
            release(&st, &auth.send_id).await;
            error(
                StatusCode::TOO_MANY_REQUESTS,
                "queue_full",
                "this project's outbound queue is full; try again later",
            )
        }
        Err(SpoolError::HostFull) => {
            tracing::warn!(send_id = %auth.send_id, "mail spool at the host ceiling");
            release(&st, &auth.send_id).await;
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "mail is temporarily unavailable; try again",
            )
        }
        Err(SpoolError::Io(e)) => {
            tracing::error!(send_id = %auth.send_id, error = %e, "mail spool write failed");
            release(&st, &auth.send_id).await;
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "mail is temporarily unavailable; try again",
            )
        }
    }
}

/// Give a reservation back now, or remember to (the worker retries pending releases).
async fn release(st: &ApiState, send_id: &str) {
    match st.policy.release(send_id).await {
        Ok(()) | Err(PolicyError::Final(_)) => {}
        Err(e) => {
            tracing::warn!(send_id, error = %e, "mail release deferred");
            if let Err(e) = st.spool.add_release(send_id).await {
                // The server's record stays reserved until its own retention ends it.
                tracing::error!(send_id, error = %e, "mail release could not be recorded");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn h(v: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(header::AUTHORIZATION, HeaderValue::from_str(v).unwrap());
        m
    }

    #[test]
    fn bearer_shape() {
        assert_eq!(
            bearer_key(&h("Bearer jkmk_abc-_09")).as_deref(),
            Some("jkmk_abc-_09")
        );
        assert_eq!(bearer_key(&h("bearer jkmk_x")).as_deref(), Some("jkmk_x"));
        assert!(bearer_key(&HeaderMap::new()).is_none());
        for bad in [
            "Bearer jkmk_",
            "Bearer jkak_abc",
            "Basic jkmk_abc",
            "Bearer  jkmk_abc",
            "Bearer jkmk_a b",
            "Bearer jkmk_a.b",
            "jkmk_abc",
        ] {
            assert!(bearer_key(&h(bad)).is_none(), "{bad}");
        }
        let long = format!("Bearer jkmk_{}", "a".repeat(200));
        assert!(bearer_key(&h(&long)).is_none());
    }

    #[test]
    fn finds_the_message_id() {
        let m = b"From: a@b\r\nMessage-ID: <msg_1@b.example>\r\nSubject: x\r\n\r\nMessage-ID: no";
        assert_eq!(message_id_of(m).as_deref(), Some("msg_1@b.example"));
        let folded = b"message-id:\r\n <x@y>\r\n\r\n";
        assert_eq!(message_id_of(folded).as_deref(), Some("x@y"));
        assert_eq!(message_id_of(b"Subject: x\r\n\r\n"), None);
    }
}
