//! Port 587 before TLS. The host speaks these few lines itself, so a mail VM is neither woken for
//! nor shown anything from a client that hasn't named it, and no password can be sent in the clear:
//! everything but `EHLO`, `NOOP`, `QUIT` and `STARTTLS` is refused.
//!
//! A line ends with `CRLF` and nothing else. Whatever the client sent *after* `STARTTLS` in the
//! clear ends the connection: read later as if it had come through TLS, it would let someone on
//! the path put commands into the client's session.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A command line with its `CRLF` (RFC 5321 §4.5.3.1.4).
const MAX_LINE: usize = 512;
/// Commands before `STARTTLS`. A mail program needs two.
const MAX_COMMANDS: usize = 20;
/// The VM's greeting, all lines.
const MAX_GREETING: usize = 2048;

/// Speak until `STARTTLS` is answered with `220`; `Err` once the connection is over. The caller
/// holds the deadline.
pub(super) async fn until_starttls<S>(io: &mut S, host_name: &str) -> Result<(), &'static str>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    say(io, &format!("220 {host_name} ESMTP\r\n")).await?;
    let mut buf = Vec::with_capacity(MAX_LINE);
    for _ in 0..MAX_COMMANDS {
        let line = match next_line(io, &mut buf).await {
            Ok(line) => line,
            Err(Broken::Gone) => return Err("closed before STARTTLS"),
            Err(Broken::Malformed) => {
                // Where the next command starts is unknown now.
                let _ = say(io, "500 5.5.2 Malformed or too long line\r\n").await;
                return Err("malformed line before STARTTLS");
            }
        };
        match command(&line) {
            Command::Ehlo => {
                let answer =
                    format!("250-{host_name}\r\n250-ENHANCEDSTATUSCODES\r\n250 STARTTLS\r\n");
                say(io, &answer).await?;
            }
            Command::Noop => say(io, "250 2.0.0 OK\r\n").await?,
            Command::Quit => {
                let _ = say(io, "221 2.0.0 Bye\r\n").await;
                return Err("quit before STARTTLS");
            }
            Command::StartTls => {
                if !buf.is_empty() {
                    return Err("bytes behind STARTTLS");
                }
                return say(io, "220 2.0.0 Ready to start TLS\r\n").await;
            }
            Command::BadArguments => say(io, "501 5.5.4 Syntax error in arguments\r\n").await?,
            Command::Other => say(io, "530 5.7.0 Must issue a STARTTLS command first\r\n").await?,
        }
    }
    let _ = say(io, "421 4.7.0 Too many commands\r\n").await;
    Err("too many commands before STARTTLS")
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Ehlo,
    Noop,
    Quit,
    StartTls,
    BadArguments,
    Other,
}

fn command(line: &[u8]) -> Command {
    let end = line.iter().position(|b| *b == b' ').unwrap_or(line.len());
    let (verb, rest) = line.split_at(end);
    let bare = rest.iter().all(|b| *b == b' ');
    match verb.to_ascii_uppercase().as_slice() {
        b"EHLO" if bare => Command::BadArguments,
        b"EHLO" => Command::Ehlo,
        b"NOOP" => Command::Noop,
        b"QUIT" => Command::Quit,
        b"STARTTLS" if bare => Command::StartTls,
        b"STARTTLS" => Command::BadArguments,
        _ => Command::Other,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Broken {
    Gone,
    Malformed,
}

/// The next line without its `CRLF`; what came after it stays in `buf`. A `CR` or `LF` by itself
/// is an error, never an end of line.
async fn next_line<S: AsyncRead + Unpin>(io: &mut S, buf: &mut Vec<u8>) -> Result<Vec<u8>, Broken> {
    loop {
        if let Some(at) = buf.iter().position(|b| matches!(b, b'\r' | b'\n')) {
            if buf[at] == b'\n' || at + 2 > MAX_LINE {
                return Err(Broken::Malformed);
            }
            match buf.get(at + 1) {
                Some(b'\n') => {
                    let line = buf[..at].to_vec();
                    buf.drain(..at + 2);
                    return Ok(line);
                }
                Some(_) => return Err(Broken::Malformed),
                None => {} // the LF may still come
            }
        } else if buf.len() >= MAX_LINE {
            return Err(Broken::Malformed);
        }
        let mut chunk = [0u8; MAX_LINE];
        match io.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Broken::Gone),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

async fn say<S: AsyncWrite + Unpin>(io: &mut S, text: &str) -> Result<(), &'static str> {
    let sent = async {
        io.write_all(text.as_bytes()).await?;
        io.flush().await
    };
    sent.await.map_err(|_| "closed before STARTTLS")
}

/// Read and drop the VM's own greeting: the client had the host's. Exactly one `220` reply, as the
/// client has asked nothing yet; anything else and there is no session.
pub(super) async fn drop_greeting<S: AsyncRead + Unpin>(vm: &mut S) -> Result<(), &'static str> {
    let (mut seen, mut total) = (Vec::new(), 0);
    let mut chunk = [0u8; 512];
    loop {
        while let Some(at) = seen.windows(2).position(|w| w == b"\r\n") {
            let line: Vec<u8> = seen.drain(..at + 2).collect();
            if !line.starts_with(b"220") {
                return Err("the mail VM didn't greet with 220");
            }
            match line[3] {
                b'-' => {}
                b' ' | b'\r' if seen.is_empty() => return Ok(()),
                _ => return Err("the mail VM's greeting is malformed"),
            }
        }
        if total >= MAX_GREETING {
            return Err("the mail VM's greeting is too long");
        }
        match vm.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err("the mail VM closed instead of greeting"),
            Ok(n) => {
                total += n;
                seen.extend_from_slice(&chunk[..n]);
            }
        }
    }
}

#[cfg(test)]
mod tests;
