//! From a prepared message to the spool (§4(d)), for every way a tenant submits: the HTTP API
//! (`POST /v1/send`, keyed) and SMTP on the host gateway (`172.16.0.1:587`, source-IP identity,
//! M3). One copy of the order that matters: the server's `authorize` sees only what the strict
//! parser read; a marketing message gets jkbase's unsubscribe headers or isn't sent
//! (P0-MAIL-11); the message is accepted only after the spool's fsyncs (P0-MAIL-5); a reservation
//! the spool couldn't take goes back.
//!
//! Callers map the outcome to their protocol (an HTTP status, an SMTP reply), and call this from
//! a task of its own, so a client that goes away can't cancel a spool write halfway.

use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, Refusal, Stream, UNSUB_HEADER_ROOM,
};

use crate::api::ApiState;
use crate::message::Prepared;
use crate::message::unsub::{body_hash, set_unsubscribe};
use crate::policy::PolicyError;
use crate::spool::{Outgoing, SpoolError};

/// One message to submit, with who sends it.
pub struct Submission {
    /// The `jkmk_` key (API: required; gateway: the optional `AUTH PLAIN` one).
    pub key: Option<String>,
    /// A gateway submission's ticket, from attesting its socket: the server resolves the project
    /// from the address in its own ticket book.
    pub gateway_ticket: Option<String>,
    pub stream: Stream,
    pub list: Option<String>,
    /// Our id; also the stamped Message-ID's left half where the tenant gave none.
    pub msg_id: String,
    pub prepared: Prepared,
    /// The envelope sender of a letter from a mail VM, for the gate to hold against `From`.
    pub mail_from: Option<String>,
    pub now: u64,
    /// Who the caller already charged for this message (a gateway session's sender, named at
    /// connect): one the gate now resolves differently is refused, not spooled.
    pub sender: Option<Sender>,
}

/// A sender as the edge charged it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub tenant_id: String,
    pub project_id: String,
}

/// Spooled: the server's send id and the message's `Message-ID` (without brackets).
#[derive(Debug)]
pub struct Accepted {
    pub send_id: String,
    pub project_id: String,
    pub message_id: String,
}

#[derive(Debug)]
pub enum SubmitError {
    /// The policy gate said no; the message is safe to show the tenant.
    Refused(Refusal),
    /// This project's outbound queue is at its ceiling.
    QueueFull,
    /// Ours: the server, the spool or the host ceiling. Try again.
    Unavailable,
    /// The gate resolved the source to another sender than [`Submission::sender`] (the address
    /// was reused mid-session). Its reservation went back; nothing was spooled.
    SenderChanged,
}

pub async fn submit(st: &ApiState, sub: Submission) -> Result<Accepted, SubmitError> {
    let Submission {
        key,
        gateway_ticket,
        stream,
        list,
        msg_id,
        mut prepared,
        mail_from,
        now,
        sender,
    } = sub;
    // A marketing message grows by jkbase's unsubscribe headers (at most UNSUB_HEADER_ROOM), so
    // the size the caps judge is the size that will be sent.
    let marketing = stream == Stream::Marketing;
    let size = prepared.bytes.len() as u64 + if marketing { UNSUB_HEADER_ROOM } else { 0 };
    let areq = AuthorizeRequest {
        key_secret: key,
        gateway_ticket,
        stream,
        from: prepared.from.clone(),
        sender: prepared.sender.clone(),
        recipients: prepared.recipients.clone(),
        size,
        list,
        body_hash: (stream == Stream::Transactional).then(|| body_hash(&prepared.bytes)),
        mail_from,
    };
    let auth: Authorization = match st.policy.authorize(&areq).await {
        Ok(AuthorizeResponse::Authorized(a)) => a,
        Ok(AuthorizeResponse::Refused(r)) => return Err(SubmitError::Refused(r)),
        Err(e) => {
            tracing::error!(error = %e, "mail authorize failed");
            return Err(SubmitError::Unavailable);
        }
    };
    // The bytes were charged to the caller's sender: a message the gate now gives to someone else
    // goes back, so it is neither charged to the wrong tenant nor sent.
    if let Some(s) = sender
        && (s.tenant_id != auth.tenant_id || s.project_id != auth.project_id)
    {
        tracing::warn!(send_id = %auth.send_id, "submission: sender changed mid-session");
        release(st, &auth.send_id).await;
        return Err(SubmitError::SenderChanged);
    }
    // P0-MAIL-11: every marketing message carries jkbase's unsubscribe headers, or isn't sent.
    if marketing {
        let with = auth
            .unsubscribe
            .as_ref()
            .and_then(|h| set_unsubscribe(&prepared.bytes, h).filter(|b| b.len() as u64 <= size));
        let Some(bytes) = with else {
            tracing::error!(send_id = %auth.send_id, "marketing send authorized without usable unsubscribe headers");
            release(st, &auth.send_id).await;
            return Err(SubmitError::Unavailable);
        };
        prepared.bytes = bytes;
    }
    let message_id = message_id_of(&prepared.bytes).unwrap_or_else(|| msg_id.clone());
    let res = st
        .spool
        .accept(
            &auth,
            Outgoing {
                letter: stream == Stream::Personal,
                msg_id: &msg_id,
                from: &prepared.from,
                recipients: &prepared.recipients,
                body: prepared.bytes,
            },
            now,
        )
        .await;
    match res {
        Ok(()) => {
            match stream {
                Stream::Personal => st.letter_wake.notify_one(),
                Stream::Transactional | Stream::Marketing => st.wake.notify_one(),
            }
            tracing::info!(send_id = %auth.send_id, project = %auth.project_id, "mail spooled");
            Ok(Accepted {
                send_id: auth.send_id,
                project_id: auth.project_id,
                message_id,
            })
        }
        Err(e) => {
            let out = match e {
                SpoolError::OverCap => SubmitError::QueueFull,
                SpoolError::HostFull => {
                    tracing::warn!(send_id = %auth.send_id, "mail spool at the host ceiling");
                    SubmitError::Unavailable
                }
                SpoolError::Io(e) => {
                    tracing::error!(send_id = %auth.send_id, error = %e, "mail spool write failed");
                    SubmitError::Unavailable
                }
            };
            release(st, &auth.send_id).await;
            Err(out)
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

/// The `Message-ID` value (without brackets) of the normalised message: ours, or the tenant's
/// own where the raw parser kept a well-formed one.
pub(crate) fn message_id_of(bytes: &[u8]) -> Option<String> {
    let head_end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(bytes.len());
    // Other headers may be in any 8-bit charset.
    let head = String::from_utf8_lossy(&bytes[..head_end]);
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
        let id = v.trim_start_matches('<').trim_end_matches('>');
        return (!id.contains(char::REPLACEMENT_CHARACTER)).then(|| id.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_message_id() {
        let m = b"From: a@b\r\nMessage-ID: <msg_1@b.example>\r\nSubject: x\r\n\r\nMessage-ID: no";
        assert_eq!(message_id_of(m).as_deref(), Some("msg_1@b.example"));
        let folded = b"message-id:\r\n <x@y>\r\n\r\n";
        assert_eq!(message_id_of(folded).as_deref(), Some("x@y"));
        assert_eq!(message_id_of(b"Subject: x\r\n\r\n"), None);
        let latin1 = b"Subject: caf\xe9\r\nMessage-ID: <x@y>\r\n\r\n";
        assert_eq!(message_id_of(latin1).as_deref(), Some("x@y"));
        assert_eq!(message_id_of(b"Message-ID: <\xe9@y>\r\n\r\n"), None);
    }
}
