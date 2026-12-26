//! With a real e2fsck, on images made here; only the kernel's mount needs the VM.

use super::*;
use std::path::PathBuf;
use std::time::Instant;

const BLOCK: u64 = 4096;
const LONG: Duration = Duration::from_secs(60);

struct Disk {
    dir: tempfile::TempDir,
    image: PathBuf,
}

fn tool(name: &str) -> Command {
    let mut c = Command::new(name);
    c.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    c
}

/// `E2FSCK`, if set: tools/build-e2fsck.sh.
fn e2fsck() -> PathBuf {
    if let Some(own) = std::env::var_os("E2FSCK") {
        return own.into();
    }
    let all = ["/usr/sbin/e2fsck", "/sbin/e2fsck"].map(PathBuf::from);
    all.into_iter().find(|p| p.exists()).expect("e2fsprogs")
}

impl Disk {
    /// An app's disk as the server makes one, with a file `f` of a's in it.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        File::create(&image).unwrap().set_len(64 << 20).unwrap();
        let made = tool("mkfs.ext4").args(["-F", "-q"]).arg(&image).status();
        assert!(made.unwrap().success());
        let d = Self { dir, image };
        std::fs::write(d.dir.path().join("a"), [b'a'; BLOCK as usize]).unwrap();
        d.debugfs("write a f");
        d
    }

    fn debugfs(&self, commands: &str) -> String {
        let file = self.dir.path().join("commands");
        std::fs::write(&file, commands).unwrap();
        let mut c = tool("debugfs");
        c.current_dir(self.dir.path()).arg("-w").arg("-f");
        let out = c.arg(&file).arg(&self.image).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    }

    /// Where block `n` of a file is on the disk.
    fn block(&self, file: &str, n: u64) -> u64 {
        let said = self.debugfs(&format!("bmap {file} {n}"));
        said.lines().last().unwrap().trim().parse().unwrap()
    }

    /// Leave a write of b's to `f` in the journal only, as a power cut does.
    fn journaled(&self) -> u64 {
        let f = self.block("f", 0);
        std::fs::write(self.dir.path().join("b"), [b'b'; BLOCK as usize]).unwrap();
        self.debugfs(&format!("jo -c\njw -b {f} b\njc"));
        assert_eq!(self.byte(f * BLOCK), b'a');
        f
    }

    fn deleted_while_open(&self) {
        let stat = self.debugfs("stat f");
        let inode = stat.split("Inode: ").nth(1).unwrap();
        let inode = inode.split_whitespace().next().unwrap();
        self.debugfs(&format!(
            "unlink f\nset_inode_field <{inode}> links_count 0\nset_super_value last_orphan {inode}"
        ));
    }

    fn byte(&self, at: u64) -> u8 {
        let mut b = [0];
        let f = File::open(&self.image).unwrap();
        f.read_exact_at(&mut b, at).unwrap();
        b[0]
    }

    fn harm(&self, at: u64, len: usize) {
        let f = File::options().write(true).open(&self.image).unwrap();
        f.write_all_at(&vec![0xa5; len], at).unwrap();
    }

    fn judged(&self) -> Result<(), String> {
        said(fsck(&self.image, &e2fsck(), LONG))
    }

    /// Stands in for e2fsck: does `script`. Written by another process, as one of ours that is
    /// open for writing while another test forks can't be run.
    fn stand_in(&self, script: &str) -> PathBuf {
        let at = self.dir.path().join("e2fsck");
        let write = r#"printf '#!/bin/sh\n%s\n' "$1" >"$0" && chmod 755 "$0""#;
        let mut c = tool("sh");
        let made = c.args(["-c", write]).arg(&at).arg(script).status();
        assert!(made.unwrap().success());
        at
    }
}

fn said(judged: Result<(), Stop>) -> Result<(), String> {
    judged.map_err(|stop| match stop {
        Stop::Bad(why) => format!("bad: {why}"),
        Stop::CouldNotTell(why) => format!("unsure: {why}"),
    })
}

fn is(judged: Result<(), String>, want: &str) {
    let got = judged.unwrap_err();
    assert!(got.contains(want), "{got}, wanted {want}");
}

#[test]
fn a_sound_disk_is_good_and_its_journal_replayed() {
    let d = Disk::new();
    assert_eq!(d.judged(), Ok(()));
    let f = d.journaled();
    assert_eq!(d.judged(), Ok(()));
    assert_eq!(d.byte(f * BLOCK), b'b');
    // Again, with nothing left to replay.
    assert_eq!(d.judged(), Ok(()));
}

/// What a running app leaves in every copy: a file deleted while still open, and the mark of a
/// disk that was mounted. A mount cleans up both; neither is damage.
#[test]
fn what_a_running_app_leaves_is_no_damage() {
    let d = Disk::new();
    d.deleted_while_open();
    d.debugfs("feature needs_recovery");
    assert_eq!(d.judged(), Ok(()));
}

/// A known limit (docs/disk-backups-design.md): with an error noted, neither e2fsck nor a mount
/// goes by the list of such files, so what they hold is left to repair.
#[test]
fn a_file_deleted_while_open_is_bad_beside_a_noted_error() {
    let d = Disk::new();
    d.deleted_while_open();
    d.debugfs("set_super_value state 3");
    is(d.judged(), "bad: its file system needs repair");
}

/// e2fsck itself calls each of these clean once it "replayed" the journal.
#[test]
fn a_journal_that_cannot_be_replayed_is_bad() {
    // The journal's own superblock; the transaction's list; its data; its end.
    for block in 0..4 {
        let d = Disk::new();
        d.journaled();
        let at = d.block("<8>", block) * BLOCK;
        d.harm(at + if block == 0 { 0 } else { 100 }, 64);
        is(d.judged(), "bad: its journal");
    }
}

#[test]
fn anything_to_repair_is_bad() {
    let d = Disk::new();
    // A wrong link count: a file system that mounts, and isn't sound.
    d.debugfs("set_inode_field f links_count 7");
    is(d.judged(), "bad: its file system needs repair");

    let d = Disk::new();
    let at = d.debugfs("imap f");
    let at = at.split("at block ").nth(1).unwrap();
    let at: u64 = at.split(',').next().unwrap().trim().parse().unwrap();
    d.harm(at * BLOCK, BLOCK as usize);
    assert!(d.judged().unwrap_err().starts_with("bad: "));

    // Cut short: the file system says it is larger than its disk.
    let d = Disk::new();
    let f = File::options().write(true).open(&d.image).unwrap();
    f.set_len(32 << 20).unwrap();
    is(d.judged(), "bad: its file system needs repair");
}

/// e2fsck would take a backup of the superblock; a mount doesn't.
#[test]
fn a_disk_without_its_own_superblock_is_bad() {
    let d = Disk::new();
    d.harm(1024 + 0x38, 2);
    is(d.judged(), "no ext4 superblock");
    let d = Disk::new();
    d.harm(1024 + 0x78, 4);
    is(d.judged(), "superblock is damaged");
    let d = Disk::new();
    for (len, why) in [(1 << 20, "no ext4"), (1024, "too short"), (0, "too short")] {
        std::fs::write(&d.image, vec![0; len]).unwrap();
        is(d.judged(), why);
    }
}

/// An app can set its clock as it likes, and a kernel's note of an old error isn't damage now.
#[test]
fn a_wrong_clock_or_an_old_error_is_no_damage() {
    let d = Disk::new();
    d.debugfs("set_super_value mtime 20990101\nset_super_value state 3");
    assert_eq!(d.judged(), Ok(()));
}

#[test]
fn an_unknown_feature_is_not_judged() {
    let d = Disk::new();
    d.debugfs("feature FEATURE_I30");
    is(d.judged(), "unsure: ");
}

/// What is made of an e2fsck that does `script`.
fn scripted(script: &str) -> Result<(), Stop> {
    let d = Disk::new();
    let ran = Ran::of(&d.stand_in(script), &["-n"], &d.image, LONG)?;
    ran.finished("a test")
}

#[test]
fn only_an_e2fsck_that_came_to_its_end_says_anything() {
    let unsure = |script: &str| match scripted(script) {
        Err(Stop::CouldNotTell(_)) => {}
        Err(Stop::Bad(why)) => panic!("{script}: bad, {why}"),
        Ok(()) => panic!("{script}: good"),
    };
    unsure("kill -9 $$");
    unsure("exit 8");
    unsure("exit 32");
    unsure("exit 127");
    unsure("echo 'Memory allocation failed'; exit 8");
    unsure("echo 'x: Cannot allocate memory' >&2; exit 12");
    unsure("echo 'Cannot allocate memory while recovering journal of x'; exit 0");
    assert!(matches!(scripted("exit 4"), Err(Stop::Bad(_))));
    assert!(matches!(scripted("exit 12"), Err(Stop::Bad(_))));
    assert!(scripted("exit 0").is_ok() && scripted("exit 1").is_ok());
    // A line for each of a million files doesn't hold it up.
    let flood = "yes 'a file of the tenant' | head -c 3000000; exit 4";
    let Err(Stop::Bad(why)) = scripted(flood) else {
        panic!("a flood is judged");
    };
    assert!(!why.contains("tenant"), "{why}");
}

/// Whatever it said before it hung.
#[test]
fn an_e2fsck_that_hangs_is_ended_and_says_nothing() {
    let d = Disk::new();
    let hangs = d.stand_in("echo 'replay was aborted'; exec sleep 600");
    let began = Instant::now();
    let judged = said(fsck(&d.image, &hangs, Duration::from_millis(200)));
    is(judged, "unsure: replaying its journal: e2fsck didn't end");
    assert!(began.elapsed() < LONG);
    for len in [0, 1 << 30, 1 << 40] {
        assert!(fsck_limit(len) * 3 <= Duration::from_secs(disk_secs(len)));
    }
}

#[test]
fn a_journal_left_as_it_was_is_not_judged() {
    let d = Disk::new();
    d.journaled();
    let idle = d.stand_in("exit 0");
    is(said(fsck(&d.image, &idle, LONG)), "unsure: e2fsck left");
}

/// Damage found on a drive that can't be read to its end is the drive's.
#[test]
fn a_drive_is_read_again_before_its_disk_is_called_bad() {
    let judged = |then: &str| {
        let d = Disk::new();
        // `$3` is the image where `-f -n` stand before it. A directory opens, and can't be read.
        let e2fsck = d.stand_in(&format!("case $1 in -E) exit 0 ;; esac\n{then}\nexit 4"));
        said(judge_with(&e2fsck, &d.image, 64 << 20, d.dir.path()))
    };
    is(judged(""), "bad: its file system needs repair");
    is(
        judged("rm \"$3\"; mkdir \"$3\""),
        "unsure: reading the disk's drive",
    );
}

#[test]
fn words_are_found_across_reads() {
    struct Bytewise<'a>(&'a [u8]);
    impl Read for Bytewise<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.len().min(buf.len()).min(3);
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }
    let mut text = vec![b'.'; 20_000];
    text.extend(b"replay was aborted.");
    let found = find(&mut Bytewise(&text), ["was aborted", "missing", "."]).unwrap();
    assert_eq!(found, [true, false, true]);
    assert_eq!(find(&mut &b""[..], ["a"]).unwrap(), [false]);
}

#[test]
fn a_kernel_without_the_means_says_nothing_of_the_disk() {
    for code in [None, Some(libc::ENOMEM), Some(libc::ENODEV)] {
        assert!(matches!(refused(code), Stop::CouldNotTell(_)));
    }
    for code in [libc::EINVAL, libc::EUCLEAN, libc::EBADMSG, libc::EIO] {
        assert!(matches!(refused(Some(code)), Stop::Bad(_)));
    }
}
