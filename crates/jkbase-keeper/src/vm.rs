//! The real [`Checker`]: opens a copy in a throwaway microVM (docs/keeper.md, "The check VM").
//!
//! The keeper's part is to lay out four files, hand them as open descriptors to the unit that
//! starts the VM, and read 4 KiB back. Nothing the VM or its starter says is trusted beyond
//! that: whatever isn't exactly an answer is "could not tell", and an answer is only ever about
//! the copy this one VM was given.

use crate::checker::{Checker, CopyFiles, CopyKind, Good, Outcome, Part};
use crate::checks::free_bytes;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use jkbase_backup::ItemKind;
use jkbase_common::copy_check::{
    ANSWER_LEN, Answer, End, Kind, Order, Question, REPLY_MAX, Reply, SECTOR, disk_secs,
    encode_part,
};
use std::fs::{File, Permissions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
/// What a copy gets to be checked in: this, and more by its size ([`own_time`]).
const BASE_SECS: u64 = 600;
/// How long the starter may take to say that time is up.
const REPLY_GRACE: Duration = Duration::from_secs(30);
/// One VM at a time is all the unit allows, and systemd takes a moment to clear the last one.
const BUSY_TRIES: u32 = 20;
const BUSY_PAUSE: Duration = Duration::from_millis(500);

pub struct VmChecker {
    /// Where `jkbase-keeper-check.socket` listens.
    pub socket: PathBuf,
    pub mem_mib: u32,
    /// Left free on the disk the scratch files go to.
    pub keep_free: u64,
}

#[async_trait]
impl Checker for VmChecker {
    fn knows(&self, kind: CopyKind) -> bool {
        guest_kind(kind, false).is_some()
    }

    async fn check(&self, copy: CopyFiles<'_>, limit: Duration) -> Outcome {
        let Some(kind) = guest_kind(copy.kind, copy.full) else {
            return Outcome::CouldNotTell("this keeper can't open this kind of copy".into());
        };
        let laid = match self.lay_out(kind, &copy) {
            Ok(Ok(laid)) => laid,
            Ok(Err(bad)) => return Outcome::Bad(bad),
            Err(e) => return Outcome::CouldNotTell(format!("{e:#}")),
        };
        let own = own_time(kind, laid.len);
        let order = Order {
            mem_mib: self.mem_mib,
            seconds: own.min(limit).as_secs().max(1),
            database: kind == Kind::Database,
            disk: is_disk(kind),
            mail: matches!(kind, Kind::Mail { .. }),
        };
        let socket = self.socket.clone();
        // It ends by itself: every read in there has a deadline.
        let asked = tokio::task::spawn_blocking(move || laid.ask(&socket, &order)).await;
        match asked {
            Ok(Ok(outcome)) => only_of_its_kind(kind, outcome),
            Ok(Err(e)) => Outcome::CouldNotTell(format!("{e:#}")),
            Err(e) => Outcome::CouldNotTell(e.to_string()),
        }
    }
}

/// The guest is a stranger's once its copy took it over, and an older server refuses the whole
/// report, every tenant's, over a fact it doesn't know. So what only a mail disk's check can find
/// is taken from no other.
fn only_of_its_kind(kind: Kind, said: Outcome) -> Outcome {
    let Outcome::Good(good) = said else {
        return said;
    };
    // Each by name, so that a fact to come has to be thought of here.
    let Good {
        what: _,
        newest_may_be_missing,
        whole_store,
    } = good;
    if (newest_may_be_missing || whole_store) && !matches!(kind, Kind::Mail { .. }) {
        return Outcome::CouldNotTell("its check answered what only a mail disk's can".into());
    }
    Outcome::Good(good)
}

fn guest_kind(kind: CopyKind, full: bool) -> Option<Kind> {
    match kind {
        CopyKind::ControlStore => Some(Kind::ControlStore),
        CopyKind::Item(ItemKind::Files) => Some(Kind::Files),
        CopyKind::Item(ItemKind::Database) => Some(Kind::Database),
        CopyKind::Item(ItemKind::Disk) => Some(Kind::Disk),
        CopyKind::Item(ItemKind::Mail) => Some(Kind::Mail { every: full }),
    }
}

/// Whether a copy is the image of a disk, which the guest's file-system check changes.
fn is_disk(kind: Kind) -> bool {
    matches!(kind, Kind::Disk | Kind::Mail { .. })
}

/// What the guest may write. A database is unpacked, restored from there into a second copy
/// and compacted; an index only has its changed pages written. A disk is changed in place, and
/// only needs somewhere to be mounted. Of a mail VM's, what the mail server writes goes there: its
/// log (512 MiB at most) copied and put in a table, and its tables merged, which are a small part
/// of a mailbox beside its letters.
fn scratch_size(kind: Kind, len: u64) -> u64 {
    let size = match kind {
        Kind::Database => len.saturating_mul(3).saturating_add(512 * MIB),
        Kind::Disk => 16 * MIB,
        Kind::Mail { .. } => 1024 * MIB + len / 4,
        _ => 256 * MIB + len / 4,
    };
    size.next_multiple_of(MIB)
}

/// A copy that hangs its VM costs this, not the day. A database is read and written three times
/// from end to end, which the unit's cap ([`crate::disk`]: 120 requests a second, of 128 KiB)
/// leaves more than twice the time for. Of a disk only the
/// file system's own tables are read, and all of it once more if they look damaged. A mail VM's
/// is that, then its store read once from end to end, part by part (the store is less than the disk,
/// and only the reading by the console, of its search index, is slower than the drive), then a
/// server asked for its letters, or for all it holds. The
/// others are read a page at a time in no order the disk likes, 64 of them a second when it is
/// an old and busy one, and are of the server's making, so less likely to hang.
fn own_time(kind: Kind, len: u64) -> Duration {
    let per_sec = match kind {
        Kind::Disk => return Duration::from_secs(disk_secs(len)),
        Kind::Mail { every } => {
            let bodies = if every { len / (2 * MIB) } else { 0 };
            let store = len / (8 * MIB);
            return Duration::from_secs(disk_secs(len) + BASE_SECS + store + bodies);
        }
        Kind::Database => 2 * MIB,
        _ => MIB / 4,
    };
    Duration::from_secs(BASE_SECS + len / per_sec)
}

/// A VM's drives, gone with this.
struct Laid {
    copy: File,
    question: File,
    answer: File,
    scratch: File,
    len: u64,
    _dir: tempfile::TempDir,
}

impl VmChecker {
    /// The inner error is the copy's fault.
    fn lay_out(&self, kind: Kind, c: &CopyFiles<'_>) -> Result<Result<Laid, String>> {
        let len = std::fs::metadata(c.main)?.len();
        // Every kind is written in whole blocks, and a drive can't be anything else.
        if len == 0 || !len.is_multiple_of(SECTOR) {
            return Ok(Err(format!("{len} bytes is no length for one")));
        }
        let beside = c.main.parent().context("a copy without a directory")?;
        let size = scratch_size(kind, len);
        let copy_mode = if is_disk(kind) { 0o666 } else { 0o444 };
        // The guest may fill the holes of a disk's image.
        let holes = match kind {
            k if is_disk(k) => len.saturating_sub(std::fs::metadata(c.main)?.blocks() * 512),
            _ => 0,
        };
        let need = size.saturating_add(holes);
        let free = free_bytes(beside)?;
        ensure!(
            free.saturating_sub(self.keep_free) >= need,
            "there is no room on disk for the {need} bytes its check needs"
        );
        let dir = tempfile::TempDir::new_in(beside)?;
        let at = |name: &str| dir.path().join(name);

        // The VM's user is a stranger to these files, and opens them again through the
        // descriptors it is passed. Nobody else gets there: the directory is ours alone.
        let open_to = |path: &Path, mode| -> Result<File> {
            std::fs::set_permissions(path, Permissions::from_mode(mode))?;
            Ok(File::options()
                .read(true)
                .write(mode & 0o200 != 0)
                .open(path)?)
        };
        let q = Question {
            kind,
            len,
            index_seq: c.index_seq,
            parts: c.parts.len() as u64,
        };
        write_question(&at("question"), &q, c.parts)?;
        File::create_new(at("answer"))?.set_len(ANSWER_LEN as u64)?;
        make_scratch(&at("scratch"), size)?;
        let copy = open_to(c.main, copy_mode)?;
        if is_disk(kind) {
            set_aside(&copy, len)?;
        }
        Ok(Ok(Laid {
            copy,
            question: open_to(&at("question"), 0o444)?,
            answer: open_to(&at("answer"), 0o666)?,
            scratch: open_to(&at("scratch"), 0o666)?,
            len,
            _dir: dir,
        }))
    }
}

fn write_question(at: &Path, q: &Question, parts: &[Part]) -> Result<()> {
    let mut w = BufWriter::new(File::create_new(at)?);
    w.write_all(&q.encode())?;
    for p in parts {
        w.write_all(&encode_part(p.id.as_bytes(), &p.facts))?;
    }
    let f = w.into_inner().map_err(|e| e.into_error())?;
    let len = f.metadata()?.len();
    Ok(f.set_len(len.next_multiple_of(SECTOR))?)
}

/// An empty file system with all its blocks set aside, so the disk can't fill up halfway.
fn make_scratch(at: &Path, size: u64) -> Result<()> {
    let f = File::create_new(at)?;
    f.set_len(size)?;
    let out = Command::new("mkfs.ext4")
        .args(["-F", "-q", "-m", "0", "-O", "^has_journal"])
        .args(["-E", "nodiscard,lazy_itable_init=1"])
        .arg(at)
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .output()
        .context("mkfs.ext4")?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("mkfs.ext4: {}", why.trim());
    }
    set_aside(&f, size)
}

/// Have the first `size` bytes of `f` on disk, what is in them unchanged: a disk that filled up
/// under a running guest would look to it like a broken drive.
fn set_aside(f: &File, size: u64) -> Result<()> {
    // SAFETY: a descriptor `f` keeps open; no memory is passed.
    let r = unsafe { libc::fallocate(f.as_raw_fd(), 0, 0, size as libc::off_t) };
    ensure!(
        r == 0,
        "setting aside {size} bytes: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

impl Laid {
    fn ask(self, socket: &Path, order: &Order) -> Result<Outcome> {
        let mut tries = 0;
        let reply = loop {
            let asked = Instant::now();
            match self.ask_once(socket, order)? {
                Some(reply) => break reply,
                // Refused for the one before, or the starter died at once.
                None if tries < BUSY_TRIES && asked.elapsed() < BUSY_PAUSE => {
                    tries += 1;
                    std::thread::sleep(BUSY_PAUSE);
                }
                None => bail!("the check VM's starter went away without a word"),
            }
        };
        let said = match &reply.end {
            End::Exited => self.answer()?,
            End::TimedOut => {
                let why = format!("the check took over {} s and was ended", order.seconds);
                return Ok(Outcome::TookTooLong(why));
            }
            End::Failed(why) => bail!("the check VM: {why}; {}", reply.console.trim()),
        };
        Ok(match said {
            Some(Answer::Good(good)) => Outcome::Good(good),
            Some(Answer::Bad(why)) => Outcome::Bad(why),
            Some(Answer::CouldNotTell(why)) => Outcome::CouldNotTell(why),
            None => bail!("the check VM gave no answer; {}", reply.console.trim()),
        })
    }

    /// `None`: it hung up without a word.
    fn ask_once(&self, socket: &Path, order: &Order) -> Result<Option<Reply>> {
        let s = UnixStream::connect(socket)
            .with_context(|| format!("the check VM's socket {}", socket.display()))?;
        let mut line = serde_json::to_vec(order)?;
        line.push(b'\n');
        let fds = [&self.copy, &self.question, &self.answer, &self.scratch];
        if let Err(e) = send(&s, &line, fds.map(|f| f.as_raw_fd())) {
            return match e.kind() {
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset => Ok(None),
                _ => Err(e).context("asking for a check VM"),
            };
        }
        s.set_read_timeout(Some(Duration::from_secs(order.seconds) + REPLY_GRACE))?;
        let mut said = Vec::new();
        let read = BufReader::new(&s)
            .take(REPLY_MAX as u64)
            .read_until(b'\n', &mut said);
        match read {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
            r => r.context("waiting for the check VM")?,
        };
        if said.is_empty() {
            return Ok(None);
        }
        let reply = serde_json::from_slice(&said).context("the starter's reply makes no sense")?;
        Ok(Some(reply))
    }

    fn answer(&self) -> Result<Option<Answer>> {
        use std::os::unix::fs::FileExt;
        let mut b = [0; ANSWER_LEN];
        self.answer.read_exact_at(&mut b, 0)?;
        Ok(Answer::decode(&b))
    }
}

/// `line` and the descriptors in one message.
fn send(s: &UnixStream, line: &[u8], fds: [RawFd; 4]) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: line.as_ptr().cast_mut().cast(),
        iov_len: line.len(),
    };
    // u64s, for the alignment of a cmsghdr.
    let mut control = [0u64; 8];
    // SAFETY: `control` is larger than one header with four descriptors, so the header and data
    // pointers stay inside it; every buffer outlives the call, which only reads them.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(size_of_val(&fds) as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of_val(&fds) as u32) as _;
        libc::CMSG_DATA(c).cast::<[RawFd; 4]>().write_unaligned(fds);
        libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
    };
    match sent {
        n if n == line.len() as isize => Ok(()),
        n if n < 0 => Err(std::io::Error::last_os_error()),
        _ => Err(std::io::ErrorKind::WriteZero.into()),
    }
}

#[cfg(test)]
#[path = "vm_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "vm_onbox.rs"]
mod onbox;
