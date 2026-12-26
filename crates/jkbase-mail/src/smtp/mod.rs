//! A strict SMTP server core (design §4(b), P0-MAIL-4), shared by inbound MX (`:25`, M4) and VM
//! submission (`172.16.0.1:587`, M3).
//!
//! The protocol rules live here; what to do with a sender, a recipient and a message is the
//! [`Handler`]'s. `smtp-proto` parses command lines and writes the EHLO reply; everything below
//! the command grammar is ours:
//!
//! - **Framing** ([`framing`]): strict CRLF everywhere. A bare LF or bare CR in a command or in
//!   DATA ends the session; end of data is only `<CRLF>.<CRLF>`. This is the SMTP-smuggling rule
//!   (the 2023 Postfix/Exim/Sendmail class): no other byte sequence ends a message, so no hidden
//!   second message can ride inside one.
//! - **Limits:** lines ≤ 1000 octets with the CRLF (RFC 5321 §4.5.3.1); the message size is
//!   enforced while DATA streams (`552` and close at the cap, not after reading it all); at most
//!   [`SmtpConfig::max_recipients`] RCPT; command, DATA and whole-session deadlines; bytes and
//!   connections per source address and in all through the admission [`Pool`].
//! - **Pipelining** (RFC 2920) is allowed with a bounded buffer: the reader only reads when no full
//!   line is buffered, so a flood of pipelined commands costs at most one line plus one read.
//! - `8BITMIME` and `SMTPUTF8` on; `CHUNKING`/`BDAT`, `VRFY` and `EXPN` off. A `BDAT` is
//!   answered and the session closed, since its chunk bytes would otherwise be read as commands.
//! - `AUTH PLAIN` (RFC 4954, RFC 4616) only where the [`Handler`] offers it (submission, M3): after
//!   EHLO, outside a transaction, once per session; the decoded response goes to the handler and
//!   is never logged.
//! - **STARTTLS** (RFC 3207): anything the client pipelined after `STARTTLS` closes the session
//!   (the 2011 plaintext command-injection class); the session state resets after the handshake.
//! - **Drain:** on stop, a session waiting for a command gets `421`; one inside DATA gets
//!   [`SmtpConfig::drain_grace`] to finish (its message is then handled normally), then `421`.
//!
//! [`Pool`]: crate::api::admission::Pool

pub mod framing;
pub mod server;
mod session;
pub mod tls;

use std::fmt;
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::time::Duration;

use async_trait::async_trait;

pub use server::serve;
pub use tls::TlsSource;

use crate::api::admission::Ticket;

/// The RFC 5321 line limit, CRLF included, for commands and message lines alike.
pub const MAX_LINE: usize = 1000;

/// One server's protocol settings.
#[derive(Clone, Debug)]
pub struct SmtpConfig {
    /// Our name in the banner, EHLO and `Received:` (`mx.{domain}`).
    pub hostname: String,
    /// The `SIZE` we advertise; a [`Handler`] may set it per peer and lower it per
    /// transaction.
    pub max_message: u64,
    pub max_recipients: usize,
    /// Messages one session may send before it's told to reconnect.
    pub max_messages: usize,
    /// Rejected commands one session may make before it's dropped.
    pub max_errors: usize,
    /// Commands one session may make in all (a NOOP loop holds a slot forever otherwise).
    pub max_commands: usize,
    /// Waiting for the next command (RFC 5321 §4.5.3.2 suggests 5 minutes).
    pub command_timeout: Duration,
    /// Waiting for the next DATA bytes.
    pub data_timeout: Duration,
    /// One message's whole DATA phase.
    pub data_deadline: Duration,
    /// One connection, start to end.
    pub session_deadline: Duration,
    /// STARTTLS handshake.
    pub tls_timeout: Duration,
    /// After stop: how long a session already in DATA may take to finish.
    pub drain_grace: Duration,
}

impl SmtpConfig {
    pub fn new(hostname: impl Into<String>, max_message: u64) -> SmtpConfig {
        SmtpConfig {
            hostname: hostname.into(),
            max_message,
            max_recipients: 100,
            max_messages: 50,
            max_errors: 10,
            // Room for every message at its recipient cap, plus HELO/MAIL/DATA/RSET each.
            max_commands: 50 * (100 + 4) + 10,
            command_timeout: Duration::from_secs(300),
            data_timeout: Duration::from_secs(180),
            data_deadline: Duration::from_secs(600),
            session_deadline: Duration::from_secs(1800),
            tls_timeout: Duration::from_secs(30),
            drain_grace: Duration::from_secs(20),
        }
    }
}

/// One reply line: `code`, enhanced status code (RFC 3463) and text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub code: u16,
    pub status: String,
    pub text: String,
}

impl Reply {
    pub fn new(code: u16, status: &str, text: impl Into<String>) -> Reply {
        Reply {
            code,
            status: status.into(),
            text: text.into(),
        }
    }

    /// The wire form, `CRLF`-terminated. The text is ours, but anything that isn't printable ASCII
    /// is replaced so a reply can never carry a line break.
    pub fn wire(&self) -> Vec<u8> {
        let text: String = self
            .text
            .chars()
            .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
            .collect();
        if self.status.is_empty() {
            format!("{} {}\r\n", self.code, text).into_bytes()
        } else {
            format!("{} {} {}\r\n", self.code, self.status, text).into_bytes()
        }
    }

    /// Drop the enhanced code: the banner, `354` and the HELO reply carry none (RFC 2034 §3).
    pub fn without_status(mut self) -> Reply {
        self.status.clear();
        self
    }

    pub fn is_positive(&self) -> bool {
        (200..400).contains(&self.code)
    }
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.code, self.status, self.text)
    }
}

/// What a handler is told about the session.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub peer: IpAddr,
    /// The EHLO/HELO name as given (syntax-checked by the parser, not verified).
    pub helo: String,
    pub tls: bool,
    pub esmtp: bool,
    /// `AUTH` succeeded in this session (reset by STARTTLS, RFC 3207 §4.2).
    pub authenticated: bool,
}

/// The transaction so far: the reverse-path and the recipients the handler accepted, each with
/// what the handler chose to remember about it.
#[derive(Debug)]
pub struct Envelope<R> {
    /// `""` for the null reverse-path.
    pub from: String,
    pub smtputf8: bool,
    /// The `SIZE` the client declared (RFC 1870); 0 if it didn't. Its claim.
    pub size: u64,
    pub recipients: Vec<(String, R)>,
    /// Where this transaction's DATA bytes are charged, when [`Handler::transaction`] named a
    /// ticket (else the session's accept-time one). It lives exactly as long as the transaction:
    /// RSET, EHLO, STARTTLS or the end of DATA drop it.
    pub charge: Option<Ticket>,
}

/// The application side of a session. Every method may refuse with a [`Reply`].
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    /// What the handler remembers about each accepted recipient.
    type Rcpt: Send + Sync + 'static;
    /// What the handler remembers about the session (from [`Handler::connect`]).
    type Conn: Default + Send + Sync + 'static;

    /// A connection just accepted, before it takes an accept slot: `Some` refuses it with that
    /// reply at once (written without waiting, then closed). For what the handler already knows
    /// about the address; it must not block.
    fn screen(&self, _peer: IpAddr) -> Option<Reply> {
        None
    }

    /// Whether [`Handler::connect`] is handed the accepted socket (a duplicate descriptor, which
    /// the handler may keep for the session): only submission needs it, to attest its peer.
    const PEER_SOCKET: bool = false;

    /// A new connection, before the banner. Refuse with a `4xx`/`5xx` to close it there. `sock`
    /// is the accepted socket when [`Handler::PEER_SOCKET`] asks for it (and it could be
    /// duplicated).
    async fn connect(&self, _peer: IpAddr, _sock: Option<OwnedFd>) -> Result<Self::Conn, Reply> {
        Ok(Self::Conn::default())
    }

    /// A `MAIL FROM` is opening a transaction: the ticket its DATA is charged to (held until the
    /// transaction ends; `None` charges the accept-time one). Refuse with a reply to refuse the
    /// `MAIL`.
    fn transaction(&self, _conn: &Self::Conn) -> Result<Option<Ticket>, Reply> {
        Ok(None)
    }

    /// STARTTLS forgets what the client said in the clear (RFC 3207 §4.2): drop from `conn`
    /// whatever `auth` put there. What `connect` learned from the peer's address stays.
    fn forget_auth(&self, _conn: &mut Self::Conn) {}

    /// Whether `AUTH PLAIN` is offered.
    fn auth_plain(&self) -> bool {
        false
    }

    /// An `AUTH PLAIN` response, base64-decoded (`authzid NUL authcid NUL passwd`, RFC 4616).
    /// `Ok` is `235`. Never log it: it holds a secret.
    async fn auth(
        &self,
        _conn: &mut Self::Conn,
        _s: &SessionInfo,
        _response: &[u8],
    ) -> Result<(), Reply> {
        Err(Reply::new(502, "5.5.1", "command not implemented"))
    }

    async fn mail_from(
        &self,
        _conn: &mut Self::Conn,
        _s: &SessionInfo,
        _from: &str,
    ) -> Result<(), Reply> {
        Ok(())
    }

    /// May `to` be a recipient of this transaction?
    async fn rcpt(
        &self,
        conn: &Self::Conn,
        s: &SessionInfo,
        txn: &Envelope<Self::Rcpt>,
        to: &str,
    ) -> Result<Self::Rcpt, Reply>;

    /// Whether too many refused commands end the session. Its number of commands is bounded anyway.
    fn limits_errors(&self, _conn: &Self::Conn) -> bool {
        true
    }

    /// The `SIZE` this peer is told, in place of the configured one.
    fn message_limit(&self, _conn: &Self::Conn, configured: u64) -> u64 {
        configured
    }

    /// The largest message this transaction takes (at most the advertised `SIZE`).
    fn max_size(&self, _conn: &Self::Conn, _txn: &Envelope<Self::Rcpt>, advertised: u64) -> u64 {
        advertised
    }

    /// The whole message, dot-unstuffed, CRLF line ends. The reply ends the transaction; a
    /// positive one is a promise (P0-MAIL-5: only after the message is durable). A `421` also ends
    /// the session (RFC 5321 §3.8).
    async fn data(
        &self,
        conn: &mut Self::Conn,
        s: &SessionInfo,
        txn: Envelope<Self::Rcpt>,
        message: Vec<u8>,
    ) -> Reply;
}
