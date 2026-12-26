//! SMTP submission on the host gateway, `172.16.0.1:587` (§4(d), D5, M3): for apps inside jkbase
//! that already speak SMTP. A second [`Handler`] on the M4 protocol core; what it accepts goes
//! through [`crate::submit`], the same strict parse, policy gate and spool as `POST /v1/send`.
//!
//! **Identity is the source address.** The per-TAP ebtables source guard pins each VM to its own
//! address, so a VM can't submit as another; the server resolves the address among this host's
//! allocations (a dedicated DB VM, `<p>.db`, is refused) and answers only for a project
//! that can send now. It does so twice: at connect (admission, below) and again at `authorize`,
//! which is the gate. The edge never decides who a sender is, and never names an address: it
//! hands the server the accepted socket itself ([`crate::attest`]), which the server reads the
//! peer from, at connect and again for each message's single-use `authorize` ticket.
//!
//! **A project's mail VM** sends what people write in their mailboxes. The server says so, with the
//! VM's role: its messages are letters, on the `personal` stream, whatever they claim, up to 25 MiB,
//! with one address in `MAIL FROM`, `From` and `Sender`. It has no mail key. It is charged per
//! project, in a pool of its own ([`crate::api::LETTER_POOL`]), so it takes nothing from any app.
//! It is let in even while its project can't send: its server then hears the gate's own answer,
//! and keeps the letter or tells the writer.
//!
//! **`AUTH PLAIN` is optional but checked** (D5): apps whose libraries insist on auth still work,
//! and the password must be a mail key of the source VM's own project, so a key from project A
//! can't send as B even from inside B's VM. No TLS: there is no certificate for `172.16.0.1`, and
//! the bridge's per-TAP port isolation means no other VM sees the session. The key is never
//! logged.
//!
//! **What a VM can cost** (every tenant hostile):
//! - Before the project is known, per address: [`SubmissionOptions::per_vm`] sessions
//!   (accept-time pool, no bytes), one store lookup per session, in that address's
//!   [`crate::api::keygate`] turn (rate-limited per source, round-robin under the platform-wide
//!   lookup cap the HTTP API shares). An address the server doesn't name gets `554` and is closed,
//!   and is then turned away at accept, before a slot or a lookup, for [`REFUSED_TTL`]:
//!   VMs whose projects can't send can't keep the pool busy with lookups that only refuse.
//! - After, per **tenant**: [`SubmissionOptions::per_tenant`] sessions, however many VMs and
//!   projects it has, so no tenant's idle sessions can fill the pool. A transaction (`MAIL FROM`
//!   to the end of DATA, or RSET) holds one of the tenant's [`crate::api::TENANT_REQUESTS`] slots
//!   in the API's send pool, and its DATA bytes are charged there (twice what is read), so SMTP
//!   and HTTP share one per-tenant cap and one memory budget ([`crate::api::SEND_BYTES`]), and no
//!   tenant's sessions can take another's room. Parse work takes the tenant's share of the same
//!   separate budget as the API, only once a message is whole. The spool's host ceiling is the one
//!   every spool shares ([`crate::spool_budget`]).
//! - Slow clients: short command and DATA timeouts and a session deadline
//!   ([`listener::config`]); a session that only idles holds its accept and tenant slots for at
//!   most a minute per command (ten minutes in all), and no send-pool slot.
//!
//! **The sender is fixed for the session.** Each message is authorized against the address
//! again, and a message whose address now resolves to another project or tenant (the VM was torn
//! down and its address reused mid-session) is refused with `421` and the session closed: its
//! bytes were charged to the old tenant, and the new owner must open its own session. If the
//! address changes hands between that question and the gate's, a letter gets `451` and an app's
//! message `550`; the session's next message is the one that gets the `421`.

pub mod listener;
mod refused;

use std::net::IpAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;

use async_trait::async_trait;
use jkbase_common::mail_attest::{ATTEST_GATEWAY, ATTEST_TICKET, AttestResponse};
use jkbase_common::mail_edge::{
    KeyResponse, LetterRecipientResponse, MAX_MESSAGE_BYTES, MAX_PERSONAL_MESSAGE_BYTES,
    RefusalCode, Stream,
};
use jkbase_common::vm_role::VmRole;

use crate::api::admission::{Refused, Ticket};
use crate::api::{ApiState, ClientId, Pool, PoolLimits, is_mail_key};
use crate::message::{
    Directives, MessageError, check_recipient, prepare_letter, prepare_submission,
};
use crate::smtp::{Envelope, Handler, Reply, SessionInfo};
use crate::submit::{Sender, Submission, SubmitError, submit};

pub use listener::{SubmissionOptions, run};
pub use refused::REFUSED_TTL;
use refused::RefusedCache;

/// The session's sender, once the server has named it.
#[derive(Default)]
pub struct Conn {
    tenant_id: String,
    project_id: String,
    role: VmRole,
    /// The `AUTH PLAIN` key, checked to be the project's own; passed to `authorize`, which checks
    /// it again.
    key: Option<String>,
    /// The session's slot among its tenant's ([`SubmissionOptions::per_tenant`]).
    _slot: Option<Ticket>,
    /// The accepted socket (a duplicate), attested again for each message's ticket.
    sock: Option<OwnedFd>,
}

pub struct SubmissionHandler {
    st: Arc<ApiState>,
    /// Sessions per tenant once named; counts only.
    sessions: Arc<Pool>,
    refused: RefusedCache,
}

impl Conn {
    /// From a mail VM: every message is a letter.
    fn letters(&self) -> bool {
        match self.role {
            VmRole::Mail => true,
            VmRole::App | VmRole::Db => false,
        }
    }

    /// Whom the session and its messages are charged to.
    fn client(&self) -> ClientId {
        match self.letters() {
            true => ClientId::Mailboxes(self.project_id.clone()),
            false => ClientId::Tenant(self.tenant_id.clone()),
        }
    }
}

impl SubmissionHandler {
    pub fn new(st: Arc<ApiState>, opts: &SubmissionOptions) -> Self {
        SubmissionHandler {
            st,
            sessions: Pool::new(PoolLimits {
                total_bytes: 0,
                total_requests: opts.max_connections,
                client_bytes: 0,
                client_requests: opts.per_tenant,
                process_bytes: 0,
                client_process_bytes: 0,
            }),
            refused: RefusedCache::default(),
        }
    }
}

fn busy() -> Reply {
    Reply::new(421, "4.3.2", "too busy; try again later")
}

fn unavailable() -> Reply {
    Reply::new(451, "4.3.0", "mail is temporarily unavailable; try again")
}

#[async_trait]
impl Handler for SubmissionHandler {
    type Rcpt = ();
    type Conn = Conn;

    fn screen(&self, peer: IpAddr) -> Option<Reply> {
        self.refused.holds(peer).then(|| {
            Reply::new(
                421,
                "4.7.1",
                "this address was refused moments ago; try again later",
            )
        })
    }

    const PEER_SOCKET: bool = true;

    async fn connect(&self, peer: IpAddr, sock: Option<OwnedFd>) -> Result<Conn, Reply> {
        let Some(sock) = sock else {
            tracing::warn!("submission: no socket to attest");
            return Err(Reply::new(
                421,
                "4.3.0",
                "mail is temporarily unavailable; try again",
            ));
        };
        let turn = match self.st.keys.turn(ClientId::from_ip(peer)).await {
            Ok(t) => t,
            Err(_) => return Err(Reply::new(421, "4.7.0", "too many connections; slow down")),
        };
        let answer = self.st.policy.attest(ATTEST_GATEWAY, sock.as_fd()).await;
        drop(turn);
        let mut conn = match answer {
            Ok(AttestResponse::Known {
                tenant_id,
                project_id,
                role,
                ..
            }) => Conn {
                tenant_id,
                project_id,
                role,
                key: None,
                _slot: None,
                sock: Some(sock),
            },
            Ok(AttestResponse::Unknown) => {
                self.refused.remember(peer);
                return Err(Reply::new(
                    554,
                    "5.7.1",
                    "this address may not submit mail: only a project's app VMs may, and only \
                     while the project can send (approved, not paused, within its bandwidth)",
                ));
            }
            Ok(AttestResponse::Unavailable) | Err(_) => {
                if let Err(e) = &answer {
                    tracing::warn!(error = %e, "submission: attestation failed");
                }
                return Err(Reply::new(
                    421,
                    "4.3.0",
                    "mail is temporarily unavailable; try again",
                ));
            }
        };
        match self.sessions.enter(conn.client()) {
            Ok(t) => conn._slot = Some(t),
            Err(Refused::Client) => {
                return Err(Reply::new(
                    421,
                    "4.7.0",
                    "too many sessions open for this account; try again",
                ));
            }
            Err(Refused::Full) => return Err(busy()),
        }
        Ok(conn)
    }

    fn transaction(&self, conn: &Conn) -> Result<Option<Ticket>, Reply> {
        let pool = match conn.letters() {
            true => &self.st.letters,
            false => &self.st.sends,
        };
        match pool.enter(conn.client()) {
            Ok(t) => Ok(Some(t)),
            Err(Refused::Client) => Err(Reply::new(
                451,
                "4.7.0",
                "too many submissions in progress for this account; try again",
            )),
            Err(Refused::Full) => Err(Reply::new(451, "4.3.2", "too busy; try again later")),
        }
    }

    fn auth_plain(&self) -> bool {
        true
    }

    fn forget_auth(&self, conn: &mut Conn) {
        conn.key = None;
    }

    async fn auth(&self, conn: &mut Conn, s: &SessionInfo, response: &[u8]) -> Result<(), Reply> {
        let bad = || Reply::new(535, "5.7.8", "authentication credentials invalid");
        if conn.letters() {
            return Err(bad());
        }
        // RFC 4616: authzid NUL authcid NUL passwd. The user name is free; the password is the key.
        let mut parts = response.split(|&b| b == 0);
        let (Some(_authzid), Some(_authcid), Some(passwd), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Reply::new(501, "5.5.2", "malformed PLAIN response"));
        };
        let Some(key) = std::str::from_utf8(passwd).ok().filter(|k| is_mail_key(k)) else {
            return Err(bad());
        };
        // A lookup per attempt, in this address's turn: guessing keys is as slow as the gate's
        // per-source rate, and the session's error limit closes it after a few.
        let Ok(turn) = self.st.keys.turn(ClientId::from_ip(s.peer)).await else {
            return Err(Reply::new(454, "4.7.0", "temporary authentication failure"));
        };
        let answer = self.st.policy.key(key).await;
        drop(turn);
        match answer {
            Ok(KeyResponse::Known {
                tenant_id,
                project_id,
            }) if tenant_id == conn.tenant_id && project_id == conn.project_id => {
                conn.key = Some(key.to_string());
                Ok(())
            }
            Ok(_) => Err(bad()),
            Err(e) => {
                tracing::warn!(error = %e, "submission: key lookup failed");
                Err(Reply::new(454, "4.7.0", "temporary authentication failure"))
            }
        }
    }

    async fn rcpt(
        &self,
        conn: &Conn,
        _s: &SessionInfo,
        txn: &Envelope<()>,
        to: &str,
    ) -> Result<(), Reply> {
        // The mail server's own notices and automatic replies stay inside.
        if conn.letters() && txn.from.is_empty() {
            return Err(Reply::new(
                550,
                "5.7.1",
                "a letter needs its writer's address in MAIL FROM",
            ));
        }
        check_recipient(to).map_err(|e| Reply::new(553, "5.1.3", e.to_string()))?;
        match conn.letters() {
            true => self.letter_recipient(conn, to).await,
            false => Ok(()),
        }
    }

    /// A letter may well go to more people it can't reach than a stranger's session may err.
    fn limits_errors(&self, conn: &Conn) -> bool {
        !conn.letters()
    }

    fn message_limit(&self, conn: &Conn, _configured: u64) -> u64 {
        match conn.letters() {
            true => MAX_PERSONAL_MESSAGE_BYTES,
            false => MAX_MESSAGE_BYTES,
        }
    }

    async fn data(
        &self,
        conn: &mut Conn,
        _s: &SessionInfo,
        txn: Envelope<()>,
        message: Vec<u8>,
    ) -> Reply {
        // This message's ticket, first: the server attests only a socket that heard from its
        // peer seconds ago (the body's last segment, now), and names the project the address has
        // now. The ticket outlives the wait for parse budget below.
        let ticket = match self.attest_ticket(conn).await {
            Ok(t) => t,
            Err(r) => return r,
        };
        let Envelope {
            from: mail_from,
            recipients,
            charge,
            ..
        } = txn;
        // Every transaction has one (`transaction` refuses the MAIL otherwise).
        let Some(charge) = charge else {
            return unavailable();
        };
        // Parse budget only now that the whole message is here, from the tenant's share, as the
        // API takes it.
        let Some(work) = charge.process(message.len()).await else {
            return Reply::new(452, "4.3.1", "insufficient resources; try later");
        };
        let recipients: Vec<String> = recipients.into_iter().map(|(r, _)| r).collect();
        let msg_id = format!("msg_{}", crate::random_hex(16));
        let now = crate::now_unix();
        let letter = conn.letters();
        let parsed = match letter {
            true => prepare_letter(&message, &recipients, &msg_id, now)
                .map(|p| (p, Directives::default())),
            false => prepare_submission(&message, &recipients, &msg_id, now),
        };
        drop(message);
        let (prepared, directives) = match parsed {
            Ok(p) => p,
            Err(MessageError::TooLarge) => return Reply::new(552, "5.3.4", "message too big"),
            Err(e @ MessageError::Invalid(_)) => return Reply::new(554, "5.6.0", e.to_string()),
        };
        let stream = match directives.stream.as_deref() {
            None if letter => Stream::Personal,
            None => Stream::Transactional,
            Some(v) => match Stream::parse(v) {
                Some(s) => s,
                None => {
                    return Reply::new(
                        554,
                        "5.6.0",
                        "Jkbase-Mail-Stream must be \"transactional\" or \"marketing\"",
                    );
                }
            },
        };
        let sub = Submission {
            key: conn.key.clone(),
            gateway_ticket: Some(ticket),
            stream,
            list: directives.list,
            msg_id,
            prepared,
            mail_from: letter.then_some(mail_from),
            now,
            sender: Some(Sender {
                tenant_id: conn.tenant_id.clone(),
                project_id: conn.project_id.clone(),
            }),
        };
        // Its own task: a session cut off mid-submit must not cancel a spool write halfway or
        // strand a reservation. The parse budget and the charge go with it.
        let st = self.st.clone();
        let task = tokio::spawn(async move {
            let r = submit(&st, sub).await;
            drop((work, charge));
            r
        });
        match task.await {
            Ok(Ok(a)) => Reply::new(
                250,
                "2.0.0",
                format!("queued as {} <{}>", a.send_id, a.message_id),
            ),
            // The server can't tell any more whose connection this is: it restarted since the
            // ticket, or the address changed hands. No fault of the letter's, which a `550` would
            // return to its writer.
            Ok(Err(SubmitError::Refused(r))) if letter && r.code == RefusalCode::Unauthorized => {
                Reply::new(451, "4.7.0", r.message)
            }
            Ok(Err(e)) => refusal_reply(e),
            Err(_) => unavailable(),
        }
    }
}

impl SubmissionHandler {
    /// This one recipient's own answer; no answer is "try again", for this one alone.
    async fn letter_recipient(&self, conn: &Conn, to: &str) -> Result<(), Reply> {
        let ticket = self.attest_ticket(conn).await?;
        match self.st.policy.letter_recipient(&ticket, to).await {
            Ok(LetterRecipientResponse::Accepted) => Ok(()),
            Ok(LetterRecipientResponse::Refused { message }) => {
                Err(Reply::new(550, "5.1.1", message))
            }
            Ok(LetterRecipientResponse::Unknown) => Err(unavailable()),
            Err(e) => {
                tracing::warn!(error = %e, "submission: recipient check failed");
                Err(unavailable())
            }
        }
    }

    async fn attest_ticket(&self, conn: &Conn) -> Result<String, Reply> {
        let Some(sock) = conn.sock.as_ref() else {
            return Err(unavailable());
        };
        match self.st.policy.attest(ATTEST_TICKET, sock.as_fd()).await {
            Ok(AttestResponse::Known {
                tenant_id,
                project_id,
                ticket: Some(t),
                role,
            }) if tenant_id == conn.tenant_id
                && project_id == conn.project_id
                && role == conn.role =>
            {
                Ok(t)
            }
            Ok(AttestResponse::Known {
                ticket: Some(_), ..
            })
            // The address changed hands mid-session (or left): transient, and a 421 closes the
            // session (the module doc's "the sender is fixed for the session"); the new owner,
            // if any, opens its own.
            | Ok(AttestResponse::Unknown) => Err(Reply::new(
                421,
                "4.7.0",
                "this address no longer submits for the project it connected as; reconnect",
            )),
            Ok(_) => Err(unavailable()),
            Err(e) => {
                tracing::warn!(error = %e, "submission: attestation failed");
                Err(unavailable())
            }
        }
    }
}

/// A refused submission as an SMTP reply: `5xx` for what retrying won't change, `4xx` for what
/// may clear (a pause, a cap, a full queue, our own trouble). The text is the gate's, written for
/// the tenant.
fn refusal_reply(e: SubmitError) -> Reply {
    let r = match e {
        SubmitError::QueueFull => {
            return Reply::new(
                452,
                "4.3.1",
                "this project's outbound queue is full; try later",
            );
        }
        SubmitError::Unavailable => return unavailable(),
        SubmitError::SenderChanged => {
            return Reply::new(
                421,
                "4.7.0",
                "this address now belongs to another project; reconnect",
            );
        }
        SubmitError::Refused(r) => r,
    };
    let (code, status) = match r.code {
        RefusalCode::Unauthorized | RefusalCode::NotApproved | RefusalCode::FromNotAllowed => {
            (550, "5.7.1")
        }
        RefusalCode::Suppressed | RefusalCode::Unsubscribed => (550, "5.7.1"),
        RefusalCode::Paused | RefusalCode::RateLimited | RefusalCode::StreamUnavailable => {
            (451, "4.7.1")
        }
        RefusalCode::BadRecipients => (550, "5.1.3"),
        RefusalCode::TooLarge => (552, "5.3.4"),
        RefusalCode::BadList => (554, "5.7.0"),
    };
    Reply::new(code, status, r.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::mail_edge::Refusal;

    fn refused(code: RefusalCode) -> u16 {
        refusal_reply(SubmitError::Refused(Refusal {
            code,
            message: "m".into(),
        }))
        .code
    }

    /// What may clear later is a 4xx (the app's SMTP library retries), what won't a 5xx.
    #[test]
    fn transient_refusals_are_4xx() {
        for c in [
            RefusalCode::Paused,
            RefusalCode::RateLimited,
            RefusalCode::StreamUnavailable,
        ] {
            assert_eq!(refused(c) / 100, 4, "{c:?}");
        }
        for c in [
            RefusalCode::Unauthorized,
            RefusalCode::NotApproved,
            RefusalCode::FromNotAllowed,
            RefusalCode::Suppressed,
            RefusalCode::BadRecipients,
            RefusalCode::TooLarge,
            RefusalCode::Unsubscribed,
            RefusalCode::BadList,
        ] {
            assert_eq!(refused(c) / 100, 5, "{c:?}");
        }
        assert_eq!(refusal_reply(SubmitError::QueueFull).code, 452);
        assert_eq!(refusal_reply(SubmitError::Unavailable).code, 451);
        assert_eq!(refusal_reply(SubmitError::SenderChanged).code, 421);
    }
}
