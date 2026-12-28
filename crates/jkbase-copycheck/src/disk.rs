//! A data disk, an app's or a mail VM's: a raw ext4 image as after a power cut, on a drive that
//! may be written, as it is only the keeper's scratch copy of the copy.
//!
//! Its journal is replayed as a real mount would, then nothing may be left to repair, then the
//! kernel mounts it. What the files in it hold is not looked at here ([`crate::mail`] does).
//!
//! **e2fsck mends too much to go by its exit code alone.** Asked for the journal only, it takes
//! the superblock from a backup, makes a new journal in place of one it can't read, and gives up
//! half-way on a damaged one, none of it an error, and then finds the rest clean. The kernel
//! refuses such a disk, or loses what the journal held.

use crate::judge::Stop;
use crate::mount;
use crate::reap::reap;
use anyhow::{Context, Result};
use jkbase_common::copy_check::disk_secs;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// In the VM's image: tools/build-e2fsck.sh.
const E2FSCK: &str = "/e2fsck";

/// Exit bits of e2fsck(8). Those above are for how it was called, or not it at all.
const MENDED: i32 = 1;
const LEFT_UNREPAIRED: i32 = 4;
const NOT_FINISHED: i32 = 8;
const ALL: i32 = 15;

/// `len`: the image's, which the VM's own time goes by.
pub fn judge(image: &Path, len: u64, scratch: &Path) -> Result<(), Stop> {
    judge_with(Path::new(E2FSCK), image, len, scratch)
}

fn judge_with(e2fsck: &Path, image: &Path, len: u64, scratch: &Path) -> Result<(), Stop> {
    let judged = fsck(image, e2fsck, fsck_limit(len));
    match judged.and_then(|()| mounts(image, &scratch.join("disk"))) {
        // A drive that can't be read looks like damage too.
        Err(Stop::Bad(why)) => {
            read_whole(image)?;
            Err(Stop::Bad(why))
        }
        r => r,
    }
}

/// Fixed words: what e2fsck says may quote names of the tenant's files.
fn bad(why: &str) -> Stop {
    Stop::Bad(why.into())
}

/// What one e2fsck may take: some damage hangs it for good. Two of them leave the VM a third of its
/// time, for all else and to say so.
fn fsck_limit(len: u64) -> Duration {
    Duration::from_secs(disk_secs(len) / 3)
}

/// Replay the journal, then look for anything to repair.
fn fsck(image: &Path, e2fsck: &Path, limit: Duration) -> Result<(), Stop> {
    Superblock::read(image)?;
    // `-p` and not `-y`: nothing that needs a person's yes is mended.
    let replay = Ran::of(e2fsck, &["-E", "journal_only", "-p"], image, limit)?;
    replay.finished("replaying its journal")?;
    // 1 is "mended something": a replay, or cleaning up after deleted files, isn't that.
    if replay.journal_damaged || replay.code == Some(MENDED) {
        return Err(bad(
            "its journal can't be replayed, or more than that had to be mended",
        ));
    }
    if Superblock::read(image)?.needs_replay() {
        let why = "e2fsck left its journal as it was";
        return Err(Stop::CouldNotTell(why.into()));
    }
    Ran::of(e2fsck, &["-f", "-n"], image, limit)?.finished("checking its file system")
}

struct Superblock([u8; 1024]);

impl Superblock {
    /// The first one, which a mount goes by, and only if a mount would take it.
    fn read(image: &Path) -> Result<Self, Stop> {
        let mut b = [0; 1024];
        let f = File::open(image).context("the disk's drive")?;
        match f.read_exact_at(&mut b, 1024) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(bad("it is too short for a file system"));
            }
            r => r.context("reading the disk's drive")?,
        }
        let sb = Self(b);
        if sb.0[0x38..0x3a] != [0x53, 0xef] {
            return Err(bad("it has no ext4 superblock"));
        }
        const METADATA_CSUM: u32 = 0x400;
        if sb.word(0x64) & METADATA_CSUM != 0 && sb.word(0x3fc) != crc32c(&sb.0[..0x3fc]) {
            return Err(bad("its superblock is damaged"));
        }
        Ok(sb)
    }

    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.0[at..at + 4].try_into().expect("4 bytes"))
    }

    fn needs_replay(&self) -> bool {
        self.word(0x60) & 0x4 != 0
    }
}

/// As ext4 has it: from all ones, and not inverted at the end.
fn crc32c(bytes: &[u8]) -> u32 {
    bytes.iter().fold(!0, |crc, b| {
        (0..8).fold(crc ^ *b as u32, |c, _| {
            (c >> 1) ^ if c & 1 != 0 { 0x82f6_3b78 } else { 0 }
        })
    })
}

/// How one e2fsck ended, and what it said that its exit code doesn't.
struct Ran {
    /// `None`: a signal.
    code: Option<i32>,
    timed_out: bool,
    /// It gave up on the journal, and calls that a success.
    journal_damaged: bool,
    /// It couldn't replay the journal for a reason of its own, and went on.
    replay_failed: bool,
    out_of_memory: bool,
}

impl Ran {
    fn of(e2fsck: &Path, args: &[&str], image: &Path, limit: Duration) -> Result<Self> {
        let (mut said, out) = std::io::pipe()?;
        let mut cmd = Command::new(e2fsck);
        cmd.args(args)
            .arg(image)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        let mut child = cmd.spawn().context("starting e2fsck")?;
        // Ours of the pipe, else it never ends.
        drop(cmd);
        let words = [
            "replay was aborted",
            "Journal checksum error",
            "Journal corrupted in",
            "while recovering journal",
            "emory",
        ];
        // Read meanwhile: it would wait for a full pipe.
        let reader = std::thread::spawn(move || find(&mut said, words));
        let status = reap(&mut child, limit)?;
        let found = reader.join().expect("no panic in a search");
        let [aborted, checksum, corrupted, replay_failed, out_of_memory] = found?;
        Ok(Self {
            code: status.and_then(|s| s.code()),
            timed_out: status.is_none(),
            journal_damaged: aborted || checksum || corrupted,
            replay_failed,
            out_of_memory,
        })
    }

    /// Whether it came to its end and left nothing to repair.
    fn finished(&self, doing: &str) -> Result<(), Stop> {
        let unsure = |why: &str| Err(Stop::CouldNotTell(format!("{doing}: {why}")));
        match self.code {
            _ if self.timed_out => unsure("e2fsck didn't end in time"),
            None => unsure("e2fsck was killed, perhaps for want of memory"),
            _ if self.replay_failed => unsure("e2fsck failed"),
            // Both bits: it stopped at the damage it found, or for want of memory.
            Some(c) if c & NOT_FINISHED != 0 && self.out_of_memory => {
                unsure("e2fsck ran out of memory")
            }
            Some(c) if c <= ALL && c & LEFT_UNREPAIRED != 0 => {
                Err(bad("its file system needs repair"))
            }
            Some(0 | MENDED) => Ok(()),
            // Also a feature this version doesn't know.
            Some(c) => unsure(&format!("e2fsck ended with {c}")),
        }
    }
}

/// Which of `words` stand in what `from` yields, read to its end but never kept: there may be a
/// line for every file.
fn find<const N: usize>(from: &mut impl Read, words: [&str; N]) -> std::io::Result<[bool; N]> {
    let mut found = [false; N];
    let overlap = words.iter().map(|w| w.len()).max().unwrap_or(1) - 1;
    let mut buf = [0; 8 << 10];
    let mut kept = 0;
    loop {
        let n = from.read(&mut buf[kept..])?;
        if n == 0 {
            return Ok(found);
        }
        let have = kept + n;
        for (seen, word) in found.iter_mut().zip(words) {
            *seen |= buf[..have]
                .windows(word.len())
                .any(|w| w == word.as_bytes());
        }
        kept = have.min(overlap);
        buf.copy_within(have - kept..have, 0);
    }
}

/// Mount it as an app's VM would, but read-only, and list its root.
fn mounts(image: &Path, at: &Path) -> Result<(), Stop> {
    std::fs::create_dir_all(at).context("the scratch disk")?;
    let what = image.to_str().context("an odd name for a drive")?;
    let flags = libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC;
    // Else the disk itself could say that the kernel is to panic.
    let listed = mount(
        what,
        &at.display().to_string(),
        "ext4",
        flags,
        "errors=continue",
    )
    .and_then(|()| Ok(std::fs::read_dir(at)?.try_for_each(|e| e.map(drop))?));
    listed.map_err(|e| {
        refused(
            e.downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error()),
        )
    })
}

/// What it means that the kernel wouldn't mount or list a file system e2fsck calls clean.
fn refused(code: Option<i32>) -> Stop {
    match code {
        None | Some(libc::ENOMEM | libc::ENODEV | libc::EOPNOTSUPP | libc::EPERM) => {
            Stop::CouldNotTell(format!("the check VM couldn't mount it: error {code:?}"))
        }
        Some(_) => bad("its file system can't be mounted"),
    }
}

/// An error is the drive's.
pub fn read_whole(image: &Path) -> Result<()> {
    let mut f = File::open(image).context("the disk's drive")?;
    let mut buf = vec![0; 1 << 20];
    while f.read(&mut buf).context("reading the disk's drive")? > 0 {}
    Ok(())
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
