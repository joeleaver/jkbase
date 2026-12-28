//! One short pause of a running VM, with a hard end.
//!
//! All requests of a pause go over one connection, which Firecracker answers in order. One mutex
//! guards that connection's sending side together with the pause's state. The watchdog takes it, turns
//! `Frozen` into `Void` and sends the resume, whatever the working thread hangs in; from then on every
//! send is refused. The work counts only if its thread turned `Frozen` into `Committed` under the same
//! mutex, so of the two only one can happen.
//!
//! What it can't cut short is a request that hangs inside Firecracker: the resume queues behind it, and
//! behind the guest's I/O ([`io_hold`](crate::io_hold) keeps that away).
//! After [`ANSWER_WAIT`] in all, from the pause on, the VM is reported as [`Resumed::No`], and the caller stops it.
//!
//! It blocks: not for an async thread.

use crate::uds::UdsAddr;
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// Firecracker's API socket, and the process every connection has to end at, if it is known: see
/// [`FirecrackerClient::pinned`](crate::firecracker::FirecrackerClient::pinned).
#[derive(Debug, Clone)]
pub struct Api {
    pub socket: PathBuf,
    pub pid: Option<u32>,
}

/// Longer than any answer of Firecracker's. One that runs a jailed VM may be the attacker's.
const MAX_ANSWER: usize = 1 << 20;

/// How long a pause may last.
pub const BUDGET: Duration = Duration::from_millis(500);
/// How long Firecracker gets for all its answers in a pause before its VM is given up.
pub const ANSWER_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Frozen,
    Committed,
    /// The budget ran out.
    Void,
    Failed,
}

/// Which device the drive is on after the pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    /// The one it was on: no request was sent, or Firecracker refused it, which changes nothing.
    Old,
    New,
    /// The request was sent and never answered.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resumed {
    Yes,
    /// Firecracker never said so: it is dead, or it hangs and the VM must be stopped.
    No,
}

#[derive(Debug)]
pub struct Outcome {
    /// All the work happened inside one unbroken pause.
    pub committed: bool,
    pub drive: Drive,
    pub resumed: Resumed,
    /// From the pause request to the resume's answer, or to the resume if the watchdog sent it.
    pub length: Duration,
    /// Of that, until the pause request was answered: it may wait for the guest's I/O, which runs on.
    pub pausing: Duration,
    /// From the resume to its answer, or to when the work was back to read it.
    pub resuming: Duration,
    pub error: Option<anyhow::Error>,
}

struct Sending {
    conn: UnixStream,
    state: State,
    /// When the resume was sent.
    ended: Option<Instant>,
}

impl Sending {
    fn send(&mut self, method: &str, path: &str, body: &str) -> std::io::Result<()> {
        // In one write, so that no request is ever half sent.
        let len = body.len();
        self.conn.write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                 Content-Length: {len}\r\n\r\n{body}"
            )
            .as_bytes(),
        )
    }

    /// Leave `Frozen` and send the resume. Nothing if somebody already did.
    fn end(&mut self, state: State) {
        if self.state == State::Frozen {
            self.state = state;
            self.ended = Some(Instant::now());
            // If this fails, `finish` resumes over a new connection.
            let _ = self.send("PATCH", "/vm", RESUME);
        }
    }
}

const PAUSE: &str = r#"{"state":"Paused"}"#;
const RESUME: &str = r#"{"state":"Resumed"}"#;

/// The answers, read by the working thread alone.
struct Answers {
    conn: UnixStream,
    buf: Vec<u8>,
    /// Requests of ours, besides the resume, that aren't answered yet.
    owed: usize,
}

impl Answers {
    fn next(&mut self, wait: Duration) -> Result<(u16, String)> {
        let until = Instant::now() + wait;
        loop {
            if let Some((status, body, used)) = parse(&self.buf)? {
                self.buf.drain(..used);
                return Ok((status, body));
            }
            if self.buf.len() > MAX_ANSWER {
                bail!("Firecracker's answer doesn't end");
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("Firecracker didn't answer within {wait:?}");
            }
            self.conn.set_read_timeout(Some(left))?;
            let mut chunk = [0; 4096];
            match self.conn.read(&mut chunk) {
                Ok(0) => bail!("Firecracker closed the connection"),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// One whole answer at the start of `buf`: status, body, and how many bytes it took.
fn parse(buf: &[u8]) -> Result<Option<(u16, String, usize)>> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&buf[..end]).context("not an HTTP answer")?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1)?.parse().ok())
        .context("an answer without a status")?;
    let mut len = 0;
    for (name, value) in lines.filter_map(|l| l.split_once(':')) {
        if name.eq_ignore_ascii_case("content-length") {
            len = value.trim().parse::<usize>().context("content-length")?;
        }
    }
    if len > MAX_ANSWER {
        bail!("an answer of {len} bytes");
    }
    let used = end + 4 + len;
    if buf.len() < used {
        return Ok(None);
    }
    let body = String::from_utf8_lossy(&buf[end + 4..used]).into_owned();
    Ok(Some((status, body, used)))
}

/// The pause, as its work sees it.
pub struct Pause<'a> {
    sending: &'a Mutex<Sending>,
    answers: Answers,
    drive: Drive,
    /// One end for every wait, as the VM may stand still all the while.
    until: Instant,
}

impl Pause<'_> {
    fn ask(&mut self, method: &str, path: &str, body: &str) -> Result<()> {
        if self.answers.owed != 0 {
            bail!("an earlier request of this pause was never answered");
        }
        {
            let mut s = lock(self.sending);
            if s.state != State::Frozen {
                bail!("the pause was over before {method} {path}");
            }
            s.send(method, path, body)?;
        }
        self.answers.owed += 1;
        let left = self.until.saturating_duration_since(Instant::now());
        let (status, body) = self.answers.next(left)?;
        self.answers.owed -= 1;
        if status >= 300 {
            bail!("Firecracker refused {method} {path}: {status} {body}");
        }
        Ok(())
    }

    /// Put drive `id` on `dev`. An error may still have moved it: [`Outcome::drive`] says.
    pub fn move_drive(&mut self, id: &str, dev: &Path) -> Result<()> {
        let body = serde_json::json!({"drive_id": id, "path_on_host": dev}).to_string();
        let before = self.answers.owed;
        let done = self.ask("PATCH", &format!("/drives/{id}"), &body);
        self.drive = match &done {
            Ok(()) => Drive::New,
            // Not sent, or answered with a refusal.
            Err(e) if self.answers.owed == before && !e.is::<std::io::Error>() => self.drive,
            Err(_) => Drive::Unknown,
        };
        done
    }
}

/// A panic under the lock can't leave the state half changed, and the resume must still go out.
fn lock(m: &Mutex<Sending>) -> std::sync::MutexGuard<'_, Sending> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pause the VM behind `api`, do `work`, resume. The VM is resumed after `budget` whether
/// `work` is done or not, and also if it fails or panics. An error means that nothing was sent.
pub fn paused(
    api: &Api,
    budget: Duration,
    work: impl FnOnce(&mut Pause<'_>) -> Result<()>,
) -> Result<Outcome> {
    let conn = connect(api)?;
    let answers = Answers {
        conn: conn.try_clone()?,
        buf: Vec::new(),
        owed: 0,
    };
    let sending = Mutex::new(Sending {
        conn,
        state: State::Frozen,
        ended: None,
    });
    let (done, watch) = channel::<()>();
    let (go, start) = channel::<()>();
    let sending = &sending;
    std::thread::scope(|scope| {
        // Running before anything is sent, so that no pause is without it.
        std::thread::Builder::new()
            .name("vm-pause-watchdog".into())
            .spawn_scoped(scope, move || {
                if start.recv().is_ok()
                    && watch.recv_timeout(budget) == Err(RecvTimeoutError::Timeout)
                {
                    lock(sending).end(State::Void);
                }
            })
            .context("no watchdog, no pause")?;
        let begun = Instant::now();
        let mut pause = Pause {
            sending,
            answers,
            drive: Drive::Old,
            until: begun + ANSWER_WAIT,
        };
        go.send(()).context("the watchdog is gone")?;
        let mut pausing = None;
        let worked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let answer = pause.ask("PATCH", "/vm", PAUSE);
            pausing = Some(begun.elapsed());
            answer?;
            work(&mut pause)
        }))
        .unwrap_or_else(|_| Err(anyhow!("the work of the pause panicked")));
        let (state, ended) = {
            let mut s = lock(sending);
            s.end(match worked {
                Ok(()) => State::Committed,
                Err(_) => State::Failed,
            });
            (s.state, s.ended.unwrap_or(begun))
        };
        drop(done);
        let resumed = finish(api, &mut pause);
        let error = match worked {
            Err(e) => Some(e),
            Ok(()) if state == State::Committed => None,
            Ok(()) => Some(anyhow!("the pause took longer than {budget:?}")),
        };
        Ok(Outcome {
            committed: state == State::Committed,
            drive: pause.drive,
            resumed,
            // The watchdog's resume was answered while the work hung: nobody saw when.
            length: match state {
                State::Void => ended - begun,
                _ => begun.elapsed(),
            },
            pausing: pausing.unwrap_or_default(),
            resuming: ended.elapsed(),
            error,
        })
    })
}

fn connect(api: &Api) -> Result<UnixStream> {
    let addr = UdsAddr::resolve(&api.socket)?;
    let conn = UnixStream::connect(addr.path())
        .with_context(|| format!("connect to {}", api.socket.display()))?;
    if let Some(pid) = api.pid {
        let peer = peer(&conn).context("who answers the socket")?;
        if peer != pid {
            bail!("the socket is answered by {peer}, not by Firecracker {pid}");
        }
    }
    // Requests are far smaller than the socket's buffer: this only bounds what can't happen.
    conn.set_write_timeout(Some(ANSWER_WAIT))?;
    Ok(conn)
}

fn peer(conn: &UnixStream) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is open, and the kernel writes at most `len` bytes of `cred`.
    let r = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    match r {
        0 => Ok(cred.pid as u32),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Read up to the resume's answer. If this connection doesn't bring it, ask over a new one.
fn finish(api: &Api, pause: &mut Pause<'_>) -> Resumed {
    let answers = &mut pause.answers;
    let left = |until: Instant| until.saturating_duration_since(Instant::now());
    while let Ok((status, _)) = answers.next(left(pause.until)) {
        if answers.owed == 0 {
            if status < 300 {
                return Resumed::Yes;
            }
            break;
        }
        // The late answer to a request the work gave up on, which can only be the last one.
        answers.owed -= 1;
        if pause.drive == Drive::Unknown {
            pause.drive = if status < 300 { Drive::New } else { Drive::Old };
        }
    }
    match once(api, "PATCH", "/vm", RESUME, left(pause.until)) {
        Ok(_) => Resumed::Yes,
        Err(_) => Resumed::No,
    }
}

/// One request over a connection of its own.
pub(crate) fn once(api: &Api, method: &str, path: &str, body: &str, wait: Duration) -> Result<String> {
    let mut s = Sending {
        conn: connect(api)?,
        state: State::Frozen,
        ended: None,
    };
    s.send(method, path, body)?;
    let mut a = Answers {
        conn: s.conn,
        buf: Vec::new(),
        owed: 0,
    };
    match a.next(wait)? {
        (status, body) if status < 300 => Ok(body),
        (status, body) => bail!("{method} {path}: {status} {body}"),
    }
}

/// Whether Firecracker answers within `wait`, which changes nothing: its answers come from the thread that
/// does its guest's I/O.
pub fn answers(api: &Api, wait: Duration) -> Result<()> {
    once(api, "GET", "/", "", wait).map(drop)
}

/// Resume the VM if a server died in its pause. Whether it was paused.
pub fn resume_if_paused(api: &Api) -> Result<bool> {
    let vm: serde_json::Value = serde_json::from_str(&once(api, "GET", "/", "", ANSWER_WAIT)?)?;
    if vm["state"] != "Paused" {
        return Ok(false);
    }
    once(api, "PATCH", "/vm", RESUME, ANSWER_WAIT)?;
    Ok(true)
}

#[cfg(test)]
#[path = "pause_tests.rs"]
mod tests;
