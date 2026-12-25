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
use hyper::body::Bytes;
use jkbase_common::mail_address::envelope_address;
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

/// Whom a letter is from and for, each as [`envelope_address`] writes it. Checked before anything is
/// connected, for no answer of the VM's could make good on these.
#[derive(Debug)]
pub struct Envelope {
    from: String,
    mailbox: String,
    sent_to: String,
}

/// A letter that is in memory, and can be sent as it is.
#[derive(Debug)]
pub struct Letter<'a> {
    envelope: Envelope,
    message: &'a [u8],
}

/// A letter's message as it comes in, for one too large to be kept in memory while a VM takes its
/// time.
pub trait Pieces: Send {
    /// The next piece; `None` once that was all, **and all of it is as it should be**: the VM is told
    /// that the letter is over on this word alone.
    fn next(&mut self) -> impl Future<Output = Result<Option<Bytes>, BrokenOff>> + Send;
}

/// The message didn't come to its end, or isn't the right one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokenOff;

/// Why a [`Letter`] can't be sent, ever. **The edge has to refuse all of these before its `250`**
/// once it takes mail for mailboxes, or the letter could only be held; one here is a fault of ours.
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

impl Envelope {
    /// `from` is `""` for none. `mailbox` is its main address, which never changes; `sent_to` the one
    /// the sender used.
    pub fn new(from: &str, mailbox: &str, sent_to: &str) -> Result<Self, Unsendable> {
        let from = match from {
            "" => String::new(),
            from => envelope_address(from).ok_or(Unsendable::Sender)?,
        };
        let mailbox = envelope_address(mailbox).ok_or(Unsendable::Mailbox)?;
        let sent_to = envelope_address(sent_to).ok_or(Unsendable::SentTo)?;
        Ok(Self {
            from,
            mailbox,
            sent_to,
        })
    }
}

impl<'a> Letter<'a> {
    /// See [`Envelope::new`]. Reads all of `message`.
    pub fn new(
        from: &str,
        mailbox: &str,
        sent_to: &str,
        message: &'a [u8],
    ) -> Result<Self, Unsendable> {
        let envelope = Envelope::new(from, mailbox, sent_to)?;
        let mut read = Read::default();
        read.on(message)?;
        read.end()?;
        Ok(Self { envelope, message })
    }

    /// For [`deliver_pieces`].
    pub fn parts(&self) -> (&Envelope, AtOnce<'a>) {
        (&self.envelope, AtOnce(self.message))
    }
}

/// What was read of a message so far, as far as it matters for what follows.
#[derive(Default)]
struct Read {
    /// `None`: nothing yet.
    last: Option<u8>,
}

impl Read {
    fn on(&mut self, piece: &[u8]) -> Result<(), Unsendable> {
        if self.last.is_none() && matches!(piece.first(), Some(b' ' | b'\t')) {
            return Err(Unsendable::NoHeader);
        }
        for &b in piece {
            if (self.last == Some(b'\r')) != (b == b'\n') {
                return Err(Unsendable::BareNewline);
            }
            self.last = Some(b);
        }
        Ok(())
    }

    fn end(&self) -> Result<(), Unsendable> {
        match self.last {
            None => Err(Unsendable::NoHeader),
            Some(b'\r') => Err(Unsendable::BareNewline),
            Some(_) => Ok(()),
        }
    }

    fn begins_a_line(&self) -> bool {
        matches!(self.last, None | Some(b'\n'))
    }
}

/// A [`Letter`]'s message, in one piece.
pub struct AtOnce<'a>(&'a [u8]);

impl Pieces for AtOnce<'_> {
    async fn next(&mut self) -> Result<Option<Bytes>, BrokenOff> {
        let all = std::mem::take(&mut self.0);
        Ok((!all.is_empty()).then(|| Bytes::copy_from_slice(all)))
    }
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
    /// The message broke off ([`Pieces`]), so the VM was never told that it was over: it has no
    /// letter. Nothing is said about the VM.
    BrokenOff,
    /// As it was sent, the message turned out to be one that can't be. The VM has no letter.
    Unsendable(Unsendable),
}

/// Deliver `letter` over a connection to the VM's [`LMTP_PORT`].
///
/// `within` is for everything, connecting included, and a hostile VM can use all of it. It should
/// leave a slow disk time to answer after the last line: cut there, the letter comes twice.
pub async fn deliver<D: Dial>(dial: &D, letter: &Letter<'_>, within: Duration) -> Delivery {
    let (envelope, mut message) = letter.parts();
    deliver_pieces(dial, envelope, &mut message, within).await
}

/// [`deliver`], with the message sent on as it comes. It isn't looked at before the VM has taken the
/// mailbox, so after another answer it may be unread.
pub async fn deliver_pieces<D: Dial, P: Pieces>(
    dial: &D,
    envelope: &Envelope,
    message: &mut P,
    within: Duration,
) -> Delivery {
    let mut at = Step::Connect;
    let done = tokio::time::timeout(within, talk(dial, envelope, message, &mut at)).await;
    match done {
        Ok(Ok(())) => Delivery::Stored,
        Ok(Err(No::Said(code @ 400..500))) => Delivery::Later { at, code },
        Ok(Err(No::Said(code @ 500..600))) => Delivery::Refused { at, code },
        Ok(Err(No::Said(code))) => Delivery::Silent {
            at,
            why: format!("answered {code}, which is none here"),
        },
        Ok(Err(No::Broken(why))) => Delivery::Silent { at, why },
        Ok(Err(No::Message(BrokenOff))) => Delivery::BrokenOff,
        Ok(Err(No::Unsendable(why))) => Delivery::Unsendable(why),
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
    Message(BrokenOff),
    Unsendable(Unsendable),
}

fn broken(why: impl std::fmt::Display) -> No {
    No::Broken(why.to_string())
}

async fn talk<D: Dial, P: Pieces>(
    dial: &D,
    envelope: &Envelope,
    message: &mut P,
    at: &mut Step,
) -> Result<(), No> {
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
    line.ask(&format!("MAIL FROM:<{}>", envelope.from), 250)
        .await?;
    *at = Step::Mailbox;
    line.ask(&format!("RCPT TO:<{}>", envelope.mailbox), 250)
        .await?;
    *at = Step::Message;
    line.ask("DATA", 354).await?;
    line.send(envelope, message).await?;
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
    async fn send<P: Pieces>(&mut self, envelope: &Envelope, message: &mut P) -> Result<(), No> {
        if !self.from_vm.buffer().is_empty() {
            return Err(broken("it answered more than it was asked"));
        }
        let Self { from_vm, to_vm } = self;
        {
            let writing = write_letter(to_vm, envelope, message);
            tokio::pin!(writing);
            let sent = tokio::select! {
                biased;
                sent = &mut writing => Some(sent),
                // Only looked at, not taken: it may be the answer to the last line, just sent.
                _ = from_vm.fill_buf() => tokio::time::timeout(EARLY_GRACE, writing).await.ok(),
            };
            match sent {
                Some(Ok(())) => return Ok(()),
                // Whatever the VM says to that.
                Some(Err(no @ (No::Message(_) | No::Unsendable(_)))) => return Err(no),
                Some(Err(_)) | None => {}
            }
        }
        // Also when it took no more: it says why, and hangs up.
        let early = tokio::time::timeout(STEP_TIMEOUT, answer(from_vm)).await;
        Err(match early {
            Ok(Ok(code @ 400..600)) => No::Said(code),
            Ok(Err(e)) => e,
            Ok(Ok(_)) | Err(_) => broken("it spoke before the letter's end"),
        })
    }
}

/// The last line is written only once the message said it was whole, and sound: without that line the
/// VM has no letter, whatever it got before.
async fn write_letter<W: AsyncWrite + Unpin, P: Pieces>(
    to: &mut W,
    envelope: &Envelope,
    message: &mut P,
) -> Result<(), No> {
    let head = format!("{HDR_SENT_TO}: {}\r\n", envelope.sent_to);
    to.write_all(head.as_bytes()).await.map_err(broken)?;
    let mut read = Read::default();
    while let Some(piece) = message.next().await.map_err(No::Message)? {
        let begins_a_line = read.begins_a_line();
        read.on(&piece).map_err(No::Unsendable)?;
        write_piece(to, &piece, begins_a_line)
            .await
            .map_err(broken)?;
    }
    read.end().map_err(No::Unsendable)?;
    let end: &[u8] = match read.begins_a_line() {
        true => b".\r\n",
        false => b"\r\n.\r\n",
    };
    to.write_all(end).await.map_err(broken)?;
    to.flush().await.map_err(broken)
}

/// A dot alone on a line would end the letter, and what follows be read as commands. So each line that
/// begins with one gets another, which the VM takes off.
async fn write_piece<W: AsyncWrite + Unpin>(
    to: &mut W,
    piece: &[u8],
    begins_a_line: bool,
) -> std::io::Result<()> {
    let mut written = 0;
    for (i, _) in piece.iter().enumerate().filter(|(_, b)| **b == b'.') {
        let first = match i {
            0 => begins_a_line,
            i => piece[i - 1] == b'\n',
        };
        if first {
            to.write_all(&piece[written..i]).await?;
            to.write_all(b".").await?;
            written = i;
        }
    }
    to.write_all(&piece[written..]).await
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
