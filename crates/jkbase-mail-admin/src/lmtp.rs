//! One letter into one mailbox, by LMTP (docs/managed-mailboxes-design.md §5.1): a connection of
//! its own, one recipient, one answer that counts.
//!
//! The sender was told `250` long before, so what is said here decides whether their letter still
//! has to be kept (P0-MAIL-3). [`Delivery::Stored`] is said on one thing alone: a `250` to the
//! whole letter. A break after its last line may mean either, and is told as [`Step::Answer`]: the
//! letter is tried again, and may then arrive twice, but never not at all.
//!
//! Who is to blame decides who has to wait (§5.4), so the answer names the step it came at.

use crate::client::{Dial, proxy_header};
use jkbase_common::mail_inbound::valid_envelope_from;
use jkbase_common::mailbox::LMTP_PORT;
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
};

/// For each answer before the letter itself: these cost the VM nothing. One that hangs here gives
/// its caller's place back early.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// For the rest of a letter once the VM has spoken in the middle of it.
const EARLY_GRACE: Duration = Duration::from_secs(1);
/// Of one answer, all its lines. The program's longest, to `LHLO`, is a few hundred.
const MAX_ANSWER: usize = 8 << 10;
/// Which of a mailbox's addresses the sender used. The edge takes out any that came with the
/// letter.
pub const HDR_SENT_TO: &str = "X-Original-To";

/// A letter that can be sent as it is. Checked before anything is connected, for no answer of the
/// VM's could make good on these.
#[derive(Debug)]
pub struct Letter<'a> {
    /// All three [`written`].
    from: String,
    mailbox: String,
    sent_to: String,
    message: &'a [u8],
}

/// Why a [`Letter`] can't be sent. The edge refuses all of these before its `250`, so one here is
/// a fault of ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsendable {
    Sender,
    Mailbox,
    SentTo,
    /// A CR or LF alone, where some programs see the end of a line and others don't (the VM
    /// refuses it too).
    BareNewline,
    /// It begins in the middle of a header, which would become part of the one put before it.
    NoHeader,
}

impl std::fmt::Display for Unsendable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Sender => "the sender is no address",
            Self::Mailbox => "the mailbox is no address",
            Self::SentTo => "the address it was sent to is none",
            Self::BareNewline => "the message holds a CR or LF alone",
            Self::NoHeader => "the message doesn't begin with a header",
        })
    }
}

impl std::error::Error for Unsendable {}

impl<'a> Letter<'a> {
    /// `from` is the envelope's, `""` for none. `mailbox` is its main address, which never changes;
    /// `sent_to` the one the sender used. Reads all of `message`.
    pub fn new(
        from: &str,
        mailbox: &str,
        sent_to: &str,
        message: &'a [u8],
    ) -> Result<Self, Unsendable> {
        let from = match from {
            "" => String::new(),
            from => written(from).ok_or(Unsendable::Sender)?,
        };
        let mailbox = written(mailbox).ok_or(Unsendable::Mailbox)?;
        let sent_to = written(sent_to).ok_or(Unsendable::SentTo)?;
        if matches!(message.first(), None | Some(b' ' | b'\t')) {
            return Err(Unsendable::NoHeader);
        }
        if !whole_newlines(message) {
            return Err(Unsendable::BareNewline);
        }
        Ok(Self {
            from,
            mailbox,
            sent_to,
            message,
        })
    }
}

/// `address` as it stands in a command or header; `None` if it is none. The edge's parser took the
/// quotes off a local part, and without them the VM refuses `some one@` for good.
///
/// No control characters and no brackets, so it ends neither the command nor the header.
fn written(address: &str) -> Option<String> {
    if !valid_envelope_from(address) {
        return None;
    }
    let (local, domain) = address.rsplit_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.starts_with('.')
        || domain.contains("..")
        || domain.contains([' ', '"', '\\', ','])
    {
        return None;
    }
    let plain =
        |c: char| c.is_ascii_alphanumeric() || !c.is_ascii() || "!#$%&'*+-/=?^_`{|}~".contains(c);
    if local
        .split('.')
        .all(|atom| !atom.is_empty() && atom.chars().all(plain))
    {
        return Some(address.to_string());
    }
    let local = local.replace('\\', "\\\\").replace('"', "\\\"");
    Some(format!("\"{local}\"@{domain}"))
}

fn whole_newlines(message: &[u8]) -> bool {
    let mut before = 0;
    for &b in message {
        if (before == b'\r') != (b == b'\n') {
            return false;
        }
        before = b;
    }
    before != b'\r'
}

/// How far a delivery got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Connect,
    /// The greeting and `LHLO`: nothing about this letter yet.
    Hello,
    Sender,
    Mailbox,
    /// `DATA`, up to the letter's last line.
    Message,
    /// All of it is sent: **it may be stored** whatever comes instead of an answer.
    Answer,
}

/// Nothing in it is the VM's own words (P0-MBX-7), only its codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// It is in the VM's queue, on its disk.
    Stored,
    /// `4xx`: not now.
    Later { at: Step, code: u16 },
    /// `5xx`: no.
    Refused { at: Step, code: u16 },
    /// No answer, or one that makes no sense.
    Silent { at: Step, why: String },
}

/// Deliver `letter` over a connection to the VM's [`LMTP_PORT`].
///
/// `within` is for everything, connecting included, and a hostile VM can use all of it. It should
/// leave a slow disk time to answer after the last line: cut there, the letter comes twice.
pub async fn deliver<D: Dial>(dial: &D, letter: &Letter<'_>, within: Duration) -> Delivery {
    let mut at = Step::Connect;
    let done = tokio::time::timeout(within, talk(dial, letter, &mut at)).await;
    match done {
        Ok(Ok(())) => Delivery::Stored,
        Ok(Err(No::Said(code @ 400..500))) => Delivery::Later { at, code },
        Ok(Err(No::Said(code @ 500..600))) => Delivery::Refused { at, code },
        Ok(Err(No::Said(code))) => Delivery::Silent {
            at,
            why: format!("answered {code}, which is none here"),
        },
        Ok(Err(No::Broken(why))) => Delivery::Silent { at, why },
        Err(_) => Delivery::Silent {
            at,
            why: format!("not done in {within:?}"),
        },
    }
}

/// Why a step wasn't done.
enum No {
    /// Another code than the one that means yes.
    Said(u16),
    Broken(String),
}

fn broken(why: impl std::fmt::Display) -> No {
    No::Broken(why.to_string())
}

async fn talk<D: Dial>(dial: &D, letter: &Letter<'_>, at: &mut Step) -> Result<(), No> {
    let stream = tokio::time::timeout(STEP_TIMEOUT, dial.dial())
        .await
        .map_err(|_| broken("no connection in time"))?
        .map_err(|e| broken(format_args!("{e:#}")))?;
    let (from_vm, to_vm) = tokio::io::split(stream);
    let mut line = Line {
        from_vm: BufReader::new(from_vm),
        to_vm: BufWriter::with_capacity(64 << 10, to_vm),
    };
    *at = Step::Hello;
    line.to_vm
        .write_all(&proxy_header(LMTP_PORT))
        .await
        .map_err(broken)?;
    line.flushed_and(220).await?;
    line.ask("LHLO localhost", 250).await?;
    *at = Step::Sender;
    // A sender in other than ASCII needs no word of its own: the program takes it as it is.
    line.ask(&format!("MAIL FROM:<{}>", letter.from), 250)
        .await?;
    *at = Step::Mailbox;
    line.ask(&format!("RCPT TO:<{}>", letter.mailbox), 250)
        .await?;
    *at = Step::Message;
    line.ask("DATA", 354).await?;
    line.send(letter).await?;
    *at = Step::Answer;
    line.answer(250).await
}

struct Line<R, W> {
    from_vm: R,
    to_vm: W,
}

impl<R, W> Line<BufReader<R>, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    async fn ask(&mut self, command: &str, yes: u16) -> Result<(), No> {
        // Said before it was asked: from here on answers would be taken for those to other
        // questions, and one of them for the letter's `250`.
        if !self.from_vm.buffer().is_empty() {
            return Err(broken("it answered more than it was asked"));
        }
        self.to_vm
            .write_all(format!("{command}\r\n").as_bytes())
            .await
            .map_err(broken)?;
        self.flushed_and(yes).await
    }

    async fn flushed_and(&mut self, yes: u16) -> Result<(), No> {
        let step = async {
            self.to_vm.flush().await.map_err(broken)?;
            self.answer(yes).await
        };
        tokio::time::timeout(STEP_TIMEOUT, step)
            .await
            .unwrap_or_else(|_| Err(broken("no answer in time")))
    }

    async fn answer(&mut self, yes: u16) -> Result<(), No> {
        match answer(&mut self.from_vm).await? {
            code if code == yes => Ok(()),
            code => Err(No::Said(code)),
        }
    }

    /// The letter with its last line. A VM that speaks meanwhile may have stopped listening, so it
    /// gets only a moment more to take the rest; its no then counts, a yes to half a letter doesn't.
    async fn send(&mut self, letter: &Letter<'_>) -> Result<(), No> {
        if !self.from_vm.buffer().is_empty() {
            return Err(broken("it answered more than it was asked"));
        }
        let Self { from_vm, to_vm } = self;
        {
            let writing = write_letter(to_vm, letter);
            tokio::pin!(writing);
            tokio::select! {
                biased;
                sent = &mut writing => return sent.map_err(broken),
                // Only looked at, not taken: it may be the answer to the last line, just sent.
                _ = from_vm.fill_buf() => {}
            }
            if let Ok(sent) = tokio::time::timeout(EARLY_GRACE, writing).await {
                return sent.map_err(broken);
            }
        }
        let early = tokio::time::timeout(STEP_TIMEOUT, answer(from_vm)).await;
        Err(match early {
            Ok(Ok(code @ 400..600)) => No::Said(code),
            Ok(Err(e)) => e,
            Ok(Ok(_)) | Err(_) => broken("it spoke before the letter's end"),
        })
    }
}

async fn write_letter<W: AsyncWrite + Unpin>(
    to: &mut W,
    letter: &Letter<'_>,
) -> std::io::Result<()> {
    let head = format!("{HDR_SENT_TO}: {}\r\n", letter.sent_to);
    to.write_all(head.as_bytes()).await?;
    let mut rest = letter.message;
    // A dot alone on a line would end the letter, and what follows be read as commands. So each
    // line that begins with one gets another, which the VM takes off.
    if rest.starts_with(b".") {
        to.write_all(b".").await?;
    }
    while let Some(end) = rest.windows(2).position(|w| w == b"\n.") {
        let (line, more) = rest.split_at(end + 1);
        to.write_all(line).await?;
        to.write_all(b".").await?;
        rest = more;
    }
    to.write_all(rest).await?;
    if !rest.ends_with(b"\r\n") {
        to.write_all(b"\r\n").await?;
    }
    to.write_all(b".\r\n").await?;
    to.flush().await
}

/// One answer's code. Leaves what follows it in the buffer.
async fn answer<R: AsyncBufRead + Unpin>(from: &mut R) -> Result<u16, No> {
    let mut left = MAX_ANSWER;
    let mut code = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        loop {
            let got = from.fill_buf().await.map_err(broken)?;
            if got.is_empty() {
                return Err(broken("it hung up"));
            }
            let end = got.iter().position(|&b| b == b'\n').map(|i| i + 1);
            let n = end.unwrap_or(got.len());
            if n > left {
                return Err(broken("its answer is too long"));
            }
            left -= n;
            line.extend_from_slice(&got[..n]);
            from.consume(n);
            if end.is_some() {
                break;
            }
        }
        let (this, last) = parse(&line).ok_or_else(|| broken("its answer makes no sense"))?;
        if *code.get_or_insert(this) != this {
            return Err(broken("its answer has two codes"));
        }
        if last {
            return Ok(this);
        }
    }
}

/// The code of one line of an answer, and whether it is the last line.
fn parse(line: &[u8]) -> Option<(u16, bool)> {
    let line = line.strip_suffix(b"\r\n")?;
    let (code, rest) = line.split_at_checked(3)?;
    if !code.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code = code
        .iter()
        .fold(0, |n, digit| n * 10 + u16::from(digit - b'0'));
    match rest.first() {
        None | Some(b' ') => Some((code, true)),
        Some(b'-') => Some((code, false)),
        Some(_) => None,
    }
}
