//! One SMTP session: the command state machine over a strict [`Reader`].

use std::os::fd::OwnedFd;
use std::sync::Arc;

use base64::Engine as _;
use smtp_proto::{AUTH_PLAIN, MAIL_BODY_BINARYMIME, MAIL_SMTPUTF8, Request};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

use jkbase_common::mail_address::canonical_address;

use super::framing::{DataError, FrameError, Phase, Reader};
use super::{Envelope, Handler, Reply, SessionInfo, SmtpConfig, TlsSource};
use crate::api::admission::Ticket;

/// Writing one reply may take this long (a client that never reads must not hold a slot).
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Why the session ended; for the log only.
#[derive(Debug)]
pub(crate) enum End {
    Quit,
    Closed,
    /// We closed it after a reply (a framing violation, a limit, a timeout, stop).
    Dropped(&'static str),
    /// The handler refused the peer before the banner. Closed at once, without the linger: the
    /// peer has been sent nothing it could be mid-way through answering, and a refused address
    /// must not keep its accept slot for the linger's 2 s (a crowd of refused VMs reconnecting
    /// would otherwise hold every slot).
    Refused,
}

pub(crate) struct Session<H: Handler> {
    cfg: Arc<SmtpConfig>,
    handler: Arc<H>,
    tls: Option<Arc<TlsSource>>,
    reader: Reader,
    /// The accept-time ticket: holds the connection's slot (and DATA bytes, for a transaction
    /// with no charge of its own, [`Envelope::charge`]).
    ticket: Ticket,
    conn: H::Conn,
    info: SessionInfo,
    /// The accepted socket for [`Handler::connect`], when the handler asks for it.
    sock: Option<OwnedFd>,
    greeted: bool,
    txn: Option<Envelope<H::Rcpt>>,
    errors: usize,
    commands: usize,
    messages: usize,
    deadline: Instant,
}

/// A reply, and whether the session ends after it.
enum Step {
    Reply(Reply),
    Close(Reply, &'static str),
    /// EHLO's multi-line reply, already formatted.
    Raw(Vec<u8>),
    /// Already answered (or the stream is gone): just end.
    Ended(&'static str),
    Quit,
}

impl<H: Handler> Session<H> {
    pub(crate) fn new(
        cfg: Arc<SmtpConfig>,
        handler: Arc<H>,
        tls: Option<Arc<TlsSource>>,
        reader: Reader,
        ticket: Ticket,
        info: SessionInfo,
        sock: Option<OwnedFd>,
    ) -> Self {
        let deadline = Instant::now() + cfg.session_deadline;
        Session {
            cfg,
            handler,
            tls,
            reader,
            ticket,
            conn: H::Conn::default(),
            info,
            sock,
            greeted: false,
            txn: None,
            errors: 0,
            commands: 0,
            messages: 0,
            deadline,
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> bool {
        let io = self.reader.io_mut();
        let w = async {
            io.write_all(bytes).await?;
            io.flush().await
        };
        matches!(tokio::time::timeout(WRITE_TIMEOUT, w).await, Ok(Ok(())))
    }

    async fn reply(&mut self, r: &Reply) -> bool {
        self.write(&r.wire()).await
    }

    pub(crate) async fn run(mut self) -> End {
        let end = self.converse().await;
        if matches!(end, End::Dropped(_)) {
            self.reader.linger().await;
        }
        end
    }

    async fn converse(&mut self) -> End {
        match self.handler.connect(self.info.peer, self.sock.take()).await {
            Ok(c) => self.conn = c,
            Err(r) => {
                self.reply(&r).await;
                return End::Refused;
            }
        }
        let banner = Reply::new(220, "", format!("{} ESMTP", self.cfg.hostname));
        if !self.reply(&banner).await {
            return End::Closed;
        }
        loop {
            let line = match self
                .reader
                .line(Phase::Command, self.cfg.command_timeout, self.deadline)
                .await
            {
                Ok(l) => l,
                Err(e) => return self.frame_end(e).await,
            };
            self.commands += 1;
            if self.commands > self.cfg.max_commands {
                self.reply(&Reply::new(421, "4.7.0", "too many commands; reconnect"))
                    .await;
                return End::Dropped("command limit");
            }
            let step = self.command(&line).await;
            match step {
                // RFC 5321 §3.8: a 421 closes the transmission channel.
                Step::Reply(r) if r.code == 421 => {
                    self.reply(&r).await;
                    return End::Dropped("421");
                }
                Step::Reply(r) => {
                    if !r.is_positive() {
                        self.errors += 1;
                    }
                    if !self.reply(&r).await {
                        return End::Closed;
                    }
                    if self.errors >= self.cfg.max_errors && self.handler.limits_errors(&self.conn)
                    {
                        self.reply(&Reply::new(421, "4.7.0", "too many errors"))
                            .await;
                        return End::Dropped("error limit");
                    }
                }
                Step::Raw(b) => {
                    if !self.write(&b).await {
                        return End::Closed;
                    }
                }
                Step::Close(r, why) => {
                    self.reply(&r).await;
                    return End::Dropped(why);
                }
                Step::Ended(why) => return End::Dropped(why),
                Step::Quit => {
                    self.reply(&Reply::new(221, "2.0.0", "bye")).await;
                    return End::Quit;
                }
            }
            // A stop seen while handling the last command (or DATA): finish here.
            if self.reader.stopping() {
                self.reply(&Reply::new(421, "4.3.2", "shutting down; try again"))
                    .await;
                return End::Dropped("stopping");
            }
        }
    }

    /// The session ends on a framing error: say why if the client can still hear it.
    async fn frame_end(&mut self, e: FrameError) -> End {
        let (r, why) = match e {
            FrameError::Closed | FrameError::Io(_) => return End::Closed,
            FrameError::BareLf => (bare_line_end(), "bare LF"),
            FrameError::BareCr => (bare_line_end(), "bare CR"),
            FrameError::LineTooLong => (Reply::new(500, "5.5.2", "line too long"), "long line"),
            FrameError::Timeout => (Reply::new(421, "4.4.2", "timeout"), "timeout"),
            FrameError::Stopping => (
                Reply::new(421, "4.3.2", "shutting down; try again"),
                "stopping",
            ),
        };
        self.reply(&r).await;
        End::Dropped(why)
    }

    async fn command(&mut self, line: &[u8]) -> Step {
        // smtp-proto wants the line end; ours is already checked strict.
        let mut wire = Vec::with_capacity(line.len() + 2);
        wire.extend_from_slice(line);
        wire.extend_from_slice(b"\r\n");
        let req = match Request::parse(&mut wire.iter()) {
            Ok(r) => r.into_owned(),
            Err(e) => return Step::Reply(parse_error(e)),
        };
        match req {
            Request::Ehlo { host } => self.hello(host, true),
            Request::Helo { host } => self.hello(host, false),
            Request::StartTls => self.starttls().await,
            Request::Mail { from } => {
                if !self.greeted {
                    return Step::Reply(Reply::new(503, "5.5.1", "EHLO first"));
                }
                if self.txn.is_some() {
                    return Step::Reply(Reply::new(503, "5.5.1", "nested MAIL"));
                }
                if self.messages >= self.cfg.max_messages {
                    return Step::Close(
                        Reply::new(421, "4.7.0", "too many messages; reconnect"),
                        "message limit",
                    );
                }
                if from.flags & MAIL_BODY_BINARYMIME != 0 {
                    return Step::Reply(Reply::new(555, "5.5.4", "BODY=BINARYMIME not supported"));
                }
                if from.size as u64 > self.max_message() {
                    return Step::Reply(Reply::new(552, "5.3.4", "message too big"));
                }
                let smtputf8 = from.flags & MAIL_SMTPUTF8 != 0;
                if !smtputf8 && !from.address.is_ascii() {
                    return Step::Reply(Reply::new(553, "5.6.7", "SMTPUTF8 needed"));
                }
                let charge = match self.handler.transaction(&self.conn) {
                    Ok(c) => c,
                    Err(r) => return Step::Reply(r),
                };
                if let Err(r) = self
                    .handler
                    .mail_from(&mut self.conn, &self.info, &from.address)
                    .await
                {
                    return Step::Reply(r);
                }
                self.txn = Some(Envelope {
                    from: from.address,
                    smtputf8,
                    size: from.size as u64,
                    recipients: Vec::new(),
                    charge,
                });
                Step::Reply(Reply::new(250, "2.1.0", "OK"))
            }
            Request::Rcpt { to } => self.rcpt(to.address).await,
            Request::Data => self.data().await,
            Request::Auth {
                mechanism,
                initial_response,
            } => self.auth(mechanism, initial_response).await,
            Request::Rset => {
                self.txn = None;
                Step::Reply(Reply::new(250, "2.0.0", "OK"))
            }
            Request::Noop { .. } => Step::Reply(Reply::new(250, "2.0.0", "OK")),
            Request::Quit => Step::Quit,
            Request::Vrfy { .. } => Step::Reply(Reply::new(252, "2.5.0", "cannot VRFY")),
            // The chunk's bytes follow the command: answering and reading on would parse them
            // as commands. Close instead.
            Request::Bdat { .. } => {
                Step::Close(Reply::new(502, "5.5.1", "BDAT not supported"), "BDAT")
            }
            Request::Expn { .. }
            | Request::Help { .. }
            | Request::Etrn { .. }
            | Request::Atrn { .. }
            | Request::Burl { .. }
            | Request::Lhlo { .. } => {
                Step::Reply(Reply::new(502, "5.5.1", "command not implemented"))
            }
        }
    }

    fn hello(&mut self, host: String, esmtp: bool) -> Step {
        self.txn = None;
        self.greeted = true;
        self.info.helo = host;
        self.info.esmtp = esmtp;
        let name = &self.cfg.hostname;
        if !esmtp {
            return Step::Reply(Reply::new(250, "", name.clone()).without_status());
        }
        let mut caps = vec![
            "PIPELINING".to_string(),
            format!("SIZE {}", self.max_message()),
            "8BITMIME".into(),
            "SMTPUTF8".into(),
            "ENHANCEDSTATUSCODES".into(),
        ];
        if !self.info.tls && self.tls.as_ref().is_some_and(|t| t.available()) {
            caps.push("STARTTLS".into());
        }
        if self.handler.auth_plain() {
            caps.push("AUTH PLAIN".into());
        }
        let mut out = format!("250-{name}\r\n");
        for (i, c) in caps.iter().enumerate() {
            let sep = if i + 1 == caps.len() { ' ' } else { '-' };
            out.push_str(&format!("250{sep}{c}\r\n"));
        }
        Step::Raw(out.into_bytes())
    }

    fn max_message(&self) -> u64 {
        self.handler.message_limit(&self.conn, self.cfg.max_message)
    }

    async fn starttls(&mut self) -> Step {
        let acceptor = match (&self.tls, self.info.tls) {
            (_, true) => return Step::Reply(Reply::new(503, "5.5.1", "already in TLS")),
            (Some(t), false) => t.acceptor(),
            (None, false) => None,
        };
        let Some(acceptor) = acceptor else {
            return Step::Reply(Reply::new(502, "5.5.1", "STARTTLS not available"));
        };
        // RFC 3207 §5: whatever the client sent after STARTTLS was sent in the clear and must
        // not be read as if it came over TLS (the plaintext command-injection class).
        if self.reader.buffered() > 0 {
            return Step::Close(
                Reply::new(554, "5.5.1", "commands pipelined after STARTTLS"),
                "STARTTLS injection",
            );
        }
        if !self
            .reply(&Reply::new(220, "2.0.0", "ready to start TLS"))
            .await
        {
            return Step::Close(Reply::new(421, "4.4.2", "write failed"), "write");
        }
        let io = self.reader.take_io();
        let hs = tokio::time::timeout(self.cfg.tls_timeout, acceptor.accept(io)).await;
        match hs {
            Ok(Ok(tls)) => {
                self.reader.set_io(Box::new(tls));
                self.info.tls = true;
                // RFC 3207 §4.2: forget everything learned before TLS.
                self.greeted = false;
                self.txn = None;
                self.info.authenticated = false;
                self.handler.forget_auth(&mut self.conn);
                self.info.helo.clear();
                Step::Raw(Vec::new())
            }
            // The stream is gone (consumed by the failed handshake): nothing more to say.
            _ => Step::Ended("TLS handshake failed"),
        }
    }

    async fn rcpt(&mut self, to: String) -> Step {
        let Some(txn) = self.txn.as_ref() else {
            return Step::Reply(Reply::new(503, "5.5.1", "MAIL first"));
        };
        if !txn.smtputf8 && !to.is_ascii() {
            return Step::Reply(Reply::new(553, "5.6.7", "SMTPUTF8 needed"));
        }
        if already_recipient(txn, &to) {
            return Step::Reply(Reply::new(250, "2.1.5", "OK (duplicate)"));
        }
        if txn.recipients.len() >= self.cfg.max_recipients {
            return Step::Reply(Reply::new(452, "4.5.3", "too many recipients"));
        }
        match self.handler.rcpt(&self.conn, &self.info, txn, &to).await {
            Ok(r) => {
                if let Some(t) = self.txn.as_mut() {
                    t.recipients.push((to, r));
                }
                Step::Reply(Reply::new(250, "2.1.5", "OK"))
            }
            Err(r) => Step::Reply(r),
        }
    }

    async fn data(&mut self) -> Step {
        let Some(txn) = self.txn.as_ref() else {
            return Step::Reply(Reply::new(503, "5.5.1", "MAIL first"));
        };
        if txn.recipients.is_empty() {
            return Step::Reply(Reply::new(554, "5.5.1", "no valid recipients"));
        }
        let limit = self.max_message();
        let max = self.handler.max_size(&self.conn, txn, limit).min(limit);
        if !self
            .reply(&Reply::new(354, "", "end data with <CR><LF>.<CR><LF>").without_status())
            .await
        {
            return Step::Close(Reply::new(421, "4.4.2", "write failed"), "write");
        }
        let deadline = self.deadline.min(Instant::now() + self.cfg.data_deadline);
        // The transaction's own charge goes to the handler with it (and is dropped, bytes and
        // all, when the handler is done); the accept-time ticket gives back what it held here.
        let txn = self.txn.as_mut().expect("checked above");
        let own = txn.charge.is_some();
        let ticket = txn.charge.as_mut().unwrap_or(&mut self.ticket);
        let mut held = 0usize;
        let read = self
            .reader
            // Twice what's read: a handler may rewrite the message (the inbound one strips and
            // prepends header fields) while the original is still alive.
            .data(max, self.cfg.data_timeout, deadline, |n| {
                let ok = ticket.reserve(2 * n).is_ok();
                if ok {
                    held += 2 * n;
                }
                ok
            })
            .await;
        let txn = self.txn.take().expect("checked above");
        let step = match read {
            Ok(message) => {
                self.messages += 1;
                Step::Reply(
                    self.handler
                        .data(&mut self.conn, &self.info, txn, message)
                        .await,
                )
            }
            Err(DataError::TooBig) => {
                Step::Close(Reply::new(552, "5.3.4", "message too big"), "too big")
            }
            Err(DataError::NoMemory) => Step::Close(
                Reply::new(452, "4.3.1", "insufficient resources; try later"),
                "memory",
            ),
            Err(DataError::Frame(e)) => {
                // frame_end replies (when the client can still hear it).
                match self.frame_end(e).await {
                    End::Dropped(w) => Step::Ended(w),
                    _ => Step::Ended("closed"),
                }
            }
        };
        if !own {
            self.ticket.release(held);
        }
        step
    }

    /// `AUTH PLAIN` (RFC 4954 §4, RFC 4616), where the handler offers it.
    async fn auth(&mut self, mechanism: u64, initial: String) -> Step {
        if !self.handler.auth_plain() {
            return Step::Reply(Reply::new(502, "5.5.1", "command not implemented"));
        }
        if !self.greeted || !self.info.esmtp {
            return Step::Reply(Reply::new(503, "5.5.1", "EHLO first"));
        }
        if self.info.authenticated {
            return Step::Reply(Reply::new(503, "5.5.1", "already authenticated"));
        }
        if self.txn.is_some() {
            return Step::Reply(Reply::new(
                503,
                "5.5.1",
                "AUTH not allowed during a transaction",
            ));
        }
        if mechanism != AUTH_PLAIN {
            return Step::Reply(Reply::new(504, "5.5.4", "only PLAIN is offered"));
        }
        let encoded = if initial.is_empty() {
            // No initial response: ask for it (an empty challenge) and read one line.
            if !self.reply(&Reply::new(334, "", "").without_status()).await {
                return Step::Ended("closed");
            }
            match self
                .reader
                .line(Phase::Command, self.cfg.command_timeout, self.deadline)
                .await
            {
                Ok(l) => l.to_vec(),
                Err(e) => {
                    return match self.frame_end(e).await {
                        End::Dropped(w) => Step::Ended(w),
                        _ => Step::Ended("closed"),
                    };
                }
            }
        } else {
            initial.into_bytes()
        };
        if encoded == b"*" {
            return Step::Reply(Reply::new(501, "5.7.0", "authentication cancelled"));
        }
        // "=" is an empty response (RFC 4954 §4); PLAIN never has one.
        let decoded = match base64::engine::general_purpose::STANDARD.decode(&encoded) {
            Ok(d) if encoded != b"=" => d,
            _ => return Step::Reply(Reply::new(501, "5.5.2", "bad base64")),
        };
        match self
            .handler
            .auth(&mut self.conn, &self.info, &decoded)
            .await
        {
            Ok(()) => {
                self.info.authenticated = true;
                Step::Reply(Reply::new(235, "2.7.0", "authenticated"))
            }
            Err(r) => Step::Reply(r),
        }
    }
}

fn bare_line_end() -> Reply {
    Reply::new(
        554,
        "5.6.0",
        "bare CR or LF not allowed; lines end in CRLF (RFC 5321 2.3.8)",
    )
}

fn parse_error(e: smtp_proto::Error) -> Reply {
    use smtp_proto::Error as E;
    match e {
        E::UnknownCommand => Reply::new(500, "5.5.1", "unknown command"),
        E::SyntaxError { syntax } => Reply::new(501, "5.5.4", format!("syntax: {syntax}")),
        E::InvalidSenderAddress => Reply::new(501, "5.1.7", "bad sender address"),
        E::InvalidRecipientAddress => Reply::new(501, "5.1.3", "bad recipient address"),
        E::InvalidParameter { param } => Reply::new(501, "5.5.4", format!("bad {param}")),
        E::UnsupportedParameter { .. } => Reply::new(555, "5.5.4", "unsupported parameter"),
        E::NeedsMoreData { .. } | E::ResponseTooLong | E::InvalidResponse { .. } => {
            Reply::new(500, "5.5.2", "syntax error")
        }
    }
}

/// Whether `to` names a mailbox already in the transaction, compared in canonical form: `A@X.example`
/// after `a@x.example`, or `a@bücher.de` after `a@xn--bcher-kva.de`, is the same mailbox, not a
/// second copy to deliver and count. An address with no canonical form (the handler refuses
/// those) falls back to a case-insensitive match.
fn already_recipient<R>(txn: &Envelope<R>, to: &str) -> bool {
    match canonical_address(to) {
        Some(c) => txn
            .recipients
            .iter()
            .any(|(r, _)| canonical_address(r).is_some_and(|r| r == c)),
        None => txn
            .recipients
            .iter()
            .any(|(r, _)| r.eq_ignore_ascii_case(to)),
    }
}
