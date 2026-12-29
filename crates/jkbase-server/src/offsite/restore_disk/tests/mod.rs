//! Made-up disks copied off-host by the real job, from a stand-in for the devices; the machine lost
//! but for its control store and keys; and then this command, as typed. No loop is made or asked for.

mod choose;
mod crash;
mod database;
mod free;
mod mail;
mod mail_apart;
mod mail_left;
mod onbox;
mod onbox_replace;
mod owner;
mod place;
mod refuse;

use super::super::disk_copy::{Outcome, Shared, Turn};
use super::super::disk_stand_in::{MB, Rig, limits, rig};
use super::super::now_unix;
use super::super::restore::cli::Console;
use super::super::restore::interrupt::Interrupt;
use super::super::restore::room::Free;
use super::super::restore::tests::command::{Logs, private};
use super::super::restore_db;
use super::choose::Kind;
use super::cli::run_with;
use super::free::{Holders, OpenElsewhere};
use super::holders::Machine;
use super::mark::{self, FileIs, Mark};
use super::place::{Places, Step};
use crate::slow_remote::fake_s3::FakeS3;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::vm_paths;
use jkbase_control::store::{BackupCopy, Project, SentObject, SnapshotMeta, Store};
use jkbase_seal::Identity;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const P: &str = "shop";
/// Another tenant's.
const OTHER: &str = "other";
const SECRET: &str = "nightly-secret-5b1d";
const SIZE: u64 = 3 * MB as u64;

type After = Box<dyn Fn(Step) -> anyhow::Result<()>>;

thread_local! {
    /// What a step does in a run from the command line.
    static AFTER: RefCell<Option<After>> = const { RefCell::new(None) };
    /// The loops on any disk.
    static LOOPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Ask the kernel for them after all: on-box only.
    static REAL_LOOPS: Cell<bool> = const { Cell::new(false) };
    /// Whoever is on those loops.
    static HOST: RefCell<free::Host> = const { RefCell::new(free::Host::STRANGERS) };
    /// The images they were asked for.
    static ASKED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// Bytes free, if not what there really are.
    static FREE: Cell<Option<u64>> = const { Cell::new(None) };
    /// The file system keeps no birth times.
    static NO_BIRTHS: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn after(s: Step) -> anyhow::Result<()> {
    AFTER.with_borrow(|f| f.as_ref().map_or(Ok(()), |f| f(s)))
}

pub(super) fn loops_on(image: &Path) -> anyhow::Result<Vec<String>> {
    if REAL_LOOPS.get() {
        return Ok(jkbase_substrate::loops_using(image)?);
    }
    ASKED.with_borrow_mut(|a| a.push(image.into()));
    Ok(LOOPS.with_borrow(Clone::clone))
}

/// Real ones for the real loops.
pub(super) fn holders(machine: &Machine) -> &dyn Holders {
    match REAL_LOOPS.get() {
        true => machine,
        false => &free::Fake,
    }
}

pub(super) fn free(at: &Path) -> anyhow::Result<Free> {
    let real = Free::at(at)?;
    Ok(Free {
        bytes: FREE.get().unwrap_or(real.bytes),
        ..real
    })
}

pub(super) fn born(of: &Metadata) -> Option<FileIs> {
    FileIs::of(of).filter(|_| !NO_BIRTHS.get())
}

/// The machine before it is lost.
struct Old {
    r: Rig,
    shared: Shared,
    of: BTreeMap<String, (Project, ItemId)>,
}

/// The new one, its server stopped.
struct New {
    dir: tempfile::TempDir,
    s3: FakeS3,
    recovery: Identity,
}

/// Two tenants with a disk each, their backups on.
async fn old() -> Old {
    let r = rig().await;
    let of = [(P, "tenant"), (OTHER, "tenant-other")];
    let of = of.map(|(id, tenant)| (id.to_string(), r.project(id, tenant)));
    let shared = Shared {
        limits: limits(),
        ..Shared::default()
    };
    Old {
        r,
        shared,
        of: of.into(),
    }
}

/// Copies are told apart by the second they were taken in.
fn next_second() {
    past(now_unix());
}

/// Wait until the second `now` is over.
fn past(now: u64) {
    while now_unix() == now {
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Old {
    /// Write `n` to `project`'s disk; returns all that is on it.
    fn write(&self, project: &str, n: u8) -> Vec<u8> {
        let image = self.r.devices.image(project);
        let f = File::options().write(true).open(&image).unwrap();
        f.write_all_at(&[n; 5000], MB as u64 + 7).unwrap();
        std::fs::read(image).unwrap()
    }

    /// Copy `project`'s disk, with `n` on it.
    async fn copy(&self, project: &str, n: u8) -> (BackupCopy, Vec<u8>) {
        let image = self.write(project, n);
        let items = self.r.store.list_backup_items(project).unwrap();
        for c in items.iter().flat_map(|(id, _)| self.r.copies(id)) {
            past(c.taken_unix);
        }
        let (p, item) = &self.of[project];
        let (devices, turn) = (self.r.devices(), Turn::default());
        let done = (self.r.worker)
            .copy_disk(&devices, &self.shared, p, *item, &turn)
            .await;
        assert_eq!(done.unwrap(), Outcome::Copied);
        (self.newest(project), image)
    }

    fn newest(&self, project: &str) -> BackupCopy {
        let copies = self.r.copies(&self.of[project].1);
        copies.into_iter().max_by_key(|c| c.taken_unix).unwrap()
    }

    /// Another copy of the file `like` names, `secs` later, as of a disk that didn't change.
    fn repeat(&self, like: &BackupCopy, secs: u64, name: &str) -> BackupCopy {
        let record = SentObject {
            name: name.into(),
            version_id: "1".into(),
        };
        let (taken, main) = (like.taken_unix + secs, like.main.clone().unwrap());
        (self.r.store)
            .record_disk_copy(&like.item, record, taken, main, 1)
            .unwrap();
        let all = self.r.copies(&like.item);
        all.into_iter().find(|c| c.record.name == name).unwrap()
    }

    fn found_bad(&self, c: &BackupCopy) {
        let (name, version) = (&c.record.name, &c.record.version_id);
        (self.r.store)
            .record_copy_verdict(name, version, false, now_unix())
            .unwrap();
    }

    /// Lose the machine, disks and all; its control store and keys are on a new one.
    fn lose(self) -> New {
        self.lose_to(tempfile::tempdir().unwrap())
    }

    fn lose_to(self, dir: tempfile::TempDir) -> New {
        let Rig {
            dir: was,
            store,
            s3,
            recovery,
            worker,
            devices,
            ..
        } = self.r;
        drop((worker, store, devices));
        let l = New { dir, s3, recovery };
        std::fs::create_dir(l.data()).unwrap();
        let copy = |from: &str, to: PathBuf| std::fs::copy(was.path().join(from), to).unwrap();
        copy("ctl.redb", l.data().join("jkbase.redb"));
        copy("host.key", l.at("host.key"));
        l.configure();
        l
    }
}

/// A machine that lost both disks, each copied once; and what was on them.
async fn lost() -> (New, Vec<u8>, Vec<u8>) {
    let o = old().await;
    let (_, p) = o.copy(P, 1).await;
    let (_, other) = o.copy(OTHER, 2).await;
    (o.lose(), p, other)
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl New {
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn data(&self) -> PathBuf {
        self.at("data")
    }

    fn control(&self) -> Store {
        Store::open(&self.data().join("jkbase.redb")).unwrap()
    }

    fn staging(&self) -> PathBuf {
        super::place::staging(&self.data())
    }

    fn places(&self, project: &str) -> Places {
        Places::of(&self.data(), project).unwrap()
    }

    fn disk(&self, project: &str) -> PathBuf {
        self.data().join(format!("data-disks/{project}.img"))
    }

    /// Give `project` a disk that this command didn't put there.
    fn make_disk(&self, project: &str, what: &[u8]) {
        std::fs::create_dir_all(self.data().join("data-disks")).unwrap();
        std::fs::write(self.disk(project), what).unwrap();
    }

    /// Let `project`'s app sleep, with its memory on disk.
    fn sleep(&self, project: &str) -> PathBuf {
        let dir = vm_paths::snapshots(&self.data(), project);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mem"), b"what it remembers").unwrap();
        let path = |f: &str| dir.join(f).to_str().unwrap().to_string();
        let meta = SnapshotMeta {
            project_id: project.into(),
            snapshot_path: path("snapshot"),
            mem_file_path: path("mem"),
            created_at: 0,
            vcpu_count: 1,
            mem_size_mib: 256,
            base_rootfs_hash: None,
            deployment_version: None,
        };
        self.control().save_snapshot_meta(&meta).unwrap();
        dir
    }

    fn remembers(&self, project: &str) -> bool {
        let files = vm_paths::snapshots(&self.data(), project).exists();
        let row = self.control().get_snapshot_meta(project).unwrap().is_some();
        assert_eq!(files, row);
        row
    }

    fn mark(&self, project: &str) -> Option<Mark> {
        mark::restored(&self.data(), &self.control(), project).unwrap()
    }

    fn copies(&self, project: &str) -> Vec<BackupCopy> {
        let all = super::choose::copies(&self.control(), project, Kind::App).unwrap();
        all.into_iter().map(|f| f.copy).collect()
    }

    fn configure(&self) {
        let env = format!("AWS_ACCESS_KEY_ID=AK1\nAWS_SECRET_ACCESS_KEY={SECRET}\n");
        private(&self.at("n.env"), &env);
        let text = format!(
            "endpoint = {:?}\nregion = \"test\"\nbucket = {:?}\ncredentials_file = {:?}\n\
             host_key_file = {:?}\nkeeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\n\
             work_dir = {:?}\n",
            self.s3.endpoint,
            self.s3.bucket,
            self.at("n.env"),
            self.at("host.key"),
            Identity::generate().to_public(),
            self.recovery.to_public(),
            self.at("work"),
        );
        private(&self.at("backup.toml"), &text);
        private(&self.at("recovery.key"), &self.recovery.to_secret_string());
    }

    async fn run(&self, args: &[&str]) -> Ran {
        self.typed(args, None, &Interrupt::default()).await
    }

    /// Run it with `after` done at each step.
    async fn run_after(&self, args: &[&str], stop: &Interrupt, after: After) -> Ran {
        AFTER.set(Some(after));
        let r = self.typed(args, None, stop).await;
        AFTER.set(None);
        r
    }

    /// It went well; returns what was printed.
    async fn done(&self, args: &[&str]) -> String {
        let r = self.run(args).await;
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{}", r.out);
        assert!(!self.staging().exists());
        r.out
    }

    /// It failed having changed nothing; returns the error.
    async fn refused(&self, args: &[&str]) -> String {
        let was = self.files();
        let r = self.run(args).await;
        assert_eq!(r.code, 1, "{}", r.out);
        assert_eq!(r.out, "", "{}", r.err);
        assert!(self.files() == was, "{}", r.err);
        r.err
    }

    /// Run it as typed, `answer` being what somebody at the terminal answers. No run may print a key.
    async fn typed(&self, more: &[&str], answer: Option<&str>, stop: &Interrupt) -> Ran {
        self.command("restore-disk", more, answer, stop).await
    }

    async fn command(
        &self,
        command: &str,
        more: &[&str],
        answer: Option<&str>,
        stop: &Interrupt,
    ) -> Ran {
        let logs = Logs::default();
        let to = logs.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || to.clone())
            .finish();
        let _logging = crate::test_log::capture(sub);
        let (data, config) = (self.data(), self.at("backup.toml"));
        let mut own = vec![
            command,
            "--data-dir",
            data.to_str().unwrap(),
            "--backup-config",
            config.to_str().unwrap(),
        ];
        if command == "restore-disk" {
            own.extend(["--mail-unpublished-source", "shop=https://example.com/ask"]);
        }
        let argv = own.iter().chain(more).map(Into::into);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut console = Console {
            input: &mut answer.unwrap_or_default().as_bytes(),
            out: &mut out,
            err: &mut err,
            terminal: answer.is_some(),
            allow_http: true,
        };
        let code = match command {
            "restore-db" => restore_db::cli::run_with(argv, &mut console, stop).await,
            _ => run_with(argv, &mut console, stop).await,
        };
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        let (out, err) = (text(out), text(err));
        let said = format!("{out}{err}{}", text(logs.0.lock().unwrap().clone()));
        let host = std::fs::read_to_string(self.at("host.key")).unwrap();
        let recovery = self.recovery.to_secret_string();
        let keys = recovery.lines().chain(host.lines()).chain([SECRET]);
        for secret in keys.filter(|k| k.len() > 8 && !k.starts_with('#')) {
            assert!(!said.contains(secret), "a key was printed");
        }
        Ran { code, out, err }
    }

    /// Every file but the control store, and what is in it.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let (mut out, mut dirs) = (BTreeMap::new(), vec![self.data()]);
        while let Some(d) = dirs.pop() {
            for f in std::fs::read_dir(d).unwrap() {
                let p = f.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if !p.ends_with("jkbase.redb") {
                    let bytes = std::fs::read(&p).unwrap();
                    out.insert(p, bytes);
                }
            }
        }
        out
    }

    /// `project`'s disk is `image`, put there from `copy`, and nothing is left of the work.
    fn assert_placed(&self, project: &str, image: &[u8], copy: &BackupCopy) {
        assert!(!self.staging().exists());
        assert!(std::fs::read(self.disk(project)).unwrap() == image);
        let md = self.disk(project).metadata().unwrap();
        assert_eq!((md.mode() & 0o777, md.nlink()), (0o600, 1));
        assert!(md.blocks() * 512 < md.len(), "its hole is filled");
        let mark = self.mark(project).unwrap();
        assert_eq!(mark.record, copy.record.name);
        assert_eq!(mark.taken_unix, copy.taken_unix);
        let own = self.data().join("disk-restore").join(project);
        for d in [own.parent().unwrap(), &own] {
            assert_eq!(d.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    /// `project`'s replaced disks, oldest first.
    fn kept(&self, project: &str) -> Vec<Vec<u8>> {
        let kept = self.places(project).kept().unwrap();
        kept.iter().map(|p| std::fs::read(p).unwrap()).collect()
    }
}
