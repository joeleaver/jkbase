//! Made-up databases copied off-host by the real job, the machine lost, its control store brought
//! back by `restore-control`, and then this command, as typed.

mod choose;
mod command;
mod crash;
mod refuse;
mod round_trip;

use super::super::config::Setup;
use super::super::files_send::tests::{PROJECT, TENANT};
use super::super::restore::Opener;
use super::super::restore::cli::Console;
use super::super::restore::interrupt::Interrupt;
use super::super::restore::room::Free;
use super::super::restore::tests::command::{Logs, private};
use super::super::restore::tests::{Up, up};
use super::super::worker::{DbCopy, Worker};
use super::super::{now_unix, restore_control};
use super::choose::Typed;
use super::cli::run_with;
use super::place::{Placer, Step, backup_id};
use crate::db_backup_store::BackupStore;
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::Sender;
use jkbase_control::store::{BackupCopy, BackupStatus, DbBackup, Store};
use jkbase_s3::{S3Client, StorageClass};
use jkbase_seal::{HostKey, Identity};
use sha2::Digest;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const SECRET: &str = "nightly-secret-5b1d";
type After = Box<dyn Fn(Step) -> anyhow::Result<()>>;

thread_local! {
    /// What a step does in a run from the command line; [`New::run_after`] sets it.
    static AFTER: std::cell::RefCell<Option<After>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn after(s: Step) -> anyhow::Result<()> {
    AFTER.with_borrow(|f| f.as_ref().map_or(Ok(()), |f| f(s)))
}

/// Another tenant's.
const OTHER: &str = "other-project";

/// The machine before it is lost.
struct Old {
    u: Up,
    worker: Worker,
}

/// The new one, its server stopped.
struct New {
    dir: tempfile::TempDir,
    s3: FakeS3,
    recovery: Identity,
}

/// Two tenants with a database each.
async fn old() -> Old {
    let u = up().await;
    u.r.add_project(OTHER, "tenant-other");
    for p in [PROJECT, OTHER] {
        u.r.control.set_deployed_tier(p, "colocated").unwrap();
    }
    let to = vec![Identity::generate().to_public(), u.recovery.to_public()];
    let setup = Setup {
        sender: Sender::new(u.r.s3.client(), to, StorageClass::Standard, u.work()).unwrap(),
        file_charge: 0,
        offer_disk_backups: false,
        hourly: None,
        keys: u.r.keys.clone(),
        work_dir: u.work(),
        reports: Default::default(),
    };
    let worker = Worker::new(setup, u.r.control.clone(), Default::default());
    Old { u, worker }
}

/// No tar at all: whatever a guest made is carried as it is.
fn database(project: &str, n: u32) -> Vec<u8> {
    format!("database {n} of {project}, no tar\0")
        .repeat(3000)
        .into_bytes()
}

impl Old {
    /// Copy database `n` of `project`, taken `ago` seconds ago.
    async fn copy(&mut self, project: &str, n: u32, ago: u64) -> BackupCopy {
        let control = &self.u.r.control;
        let db = control.db_incarnation(project).unwrap().unwrap();
        let tar = self.u.work().with_file_name("db.tar");
        let data = database(project, n);
        std::fs::write(&tar, &data).unwrap();
        let job = DbCopy {
            backup_id: "b".into(),
            project_id: project.into(),
            generation: db.project_generation,
            db_incarnation: db.incarnation,
            tar,
            tar_sha256: format!("{:x}", sha2::Sha256::digest(&data)),
            taken_unix: now_unix() - ago,
        };
        assert!(self.worker.send_db_copy(&job).await.unwrap());
        let mut all = copies(&self.u.r.control, project);
        all.retain(|c| c.taken_unix == job.taken_unix);
        assert_eq!(all.len(), 1);
        all.remove(0)
    }

    /// Lose the machine, and bring its control store back on a new one.
    async fn lose(self) -> New {
        self.worker.send_control_store().await.unwrap();
        let l = New {
            dir: tempfile::tempdir().unwrap(),
            s3: self.u.r.s3,
            recovery: self.u.recovery,
        };
        std::fs::create_dir(l.data()).unwrap();
        l.configure();
        let r = l.restore_control(&[]).await;
        assert!(r.out.contains("Restored the control store"), "{}", r.out);
        l
    }
}

/// A machine that lost one copy of each tenant's database, an hour old.
async fn lost() -> New {
    let mut o = old().await;
    for p in [PROJECT, OTHER] {
        o.copy(p, 1, 3600).await;
    }
    o.lose().await
}

/// `project`'s database copies, oldest first.
fn copies(control: &Store, project: &str) -> Vec<BackupCopy> {
    let all = super::choose::copies(control, project).unwrap();
    all.into_iter().map(|f| f.copy).collect()
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl New {
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn control(&self) -> Store {
        Store::open(&self.data().join("jkbase.redb")).unwrap()
    }

    fn backups(&self) -> BackupStore {
        BackupStore::new(&self.data())
    }

    fn staging(&self) -> PathBuf {
        super::place::staging(&self.backups())
    }

    fn host_key(&self) -> HostKey {
        HostKey::load(&self.dir.path().join("host.key")).unwrap()
    }

    fn configure(&self) {
        let at = |name: &str| self.dir.path().join(name);
        let env = format!("AWS_ACCESS_KEY_ID=AK1\nAWS_SECRET_ACCESS_KEY={SECRET}\n");
        private(&at("n.env"), &env);
        let text = format!(
            "endpoint = {:?}\nregion = \"test\"\nbucket = {:?}\ncredentials_file = {:?}\n\
             host_key_file = {:?}\nkeeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\n\
             work_dir = {:?}\n",
            self.s3.endpoint,
            self.s3.bucket,
            at("n.env"),
            at("host.key"),
            Identity::generate().to_public(),
            self.recovery.to_public(),
            at("work"),
        );
        private(&at("backup.toml"), &text);
        private(&at("recovery.key"), &self.recovery.to_secret_string());
    }

    fn recovery_file(&self) -> String {
        let p = self.dir.path().join("recovery.key");
        p.to_str().unwrap().to_string()
    }

    async fn restore_control(&self, more: &[&str]) -> Ran {
        let key = self.recovery_file();
        let mut args = vec!["--newest", "--yes", "--recovery-key-file", &key];
        args.extend(more);
        let r = self
            .typed("restore-control", &args, &Interrupt::default())
            .await;
        assert_eq!(r.code, 0, "{}", r.err);
        r
    }

    async fn run(&self, args: &[&str]) -> Ran {
        self.typed("restore-db", args, &Interrupt::default()).await
    }

    /// Run it with `after` done at each step.
    async fn run_after(&self, args: &[&str], stop: &Interrupt, after: After) -> Ran {
        AFTER.set(Some(after));
        let r = self.typed("restore-db", args, stop).await;
        AFTER.set(None);
        r
    }

    /// It went well; returns what was printed.
    async fn done(&self, args: &[&str]) -> String {
        let r = self.run(args).await;
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{}", r.out);
        r.out
    }

    /// It failed having changed nothing; returns the error.
    async fn refused(&self, args: &[&str]) -> String {
        let was = self.stored();
        let r = self.run(args).await;
        assert_eq!(r.code, 1, "{}", r.out);
        assert_eq!(r.out, "", "{}", r.err);
        assert_eq!(self.stored(), was);
        assert!(!self.staging().exists());
        r.err
    }

    /// Run `command` as typed. No run may print a key.
    async fn typed(&self, command: &str, more: &[&str], stop: &Interrupt) -> Ran {
        let logs = Logs::default();
        let to = logs.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || to.clone())
            .finish();
        let _logging = tracing::subscriber::set_default(sub);
        let (data, config) = (self.data(), self.dir.path().join("backup.toml"));
        let own = [
            command,
            "--data-dir",
            data.to_str().unwrap(),
            "--backup-config",
            config.to_str().unwrap(),
        ];
        let argv = own.iter().chain(more).map(Into::into);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut console = Console {
            input: &mut &b""[..],
            out: &mut out,
            err: &mut err,
            terminal: false,
            allow_http: true,
        };
        let code = if command == "restore-control" {
            restore_control::cli::run_with(argv, &mut console, stop).await
        } else {
            run_with(argv, &mut console, stop).await
        };
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        let (out, err) = (text(out), text(err));
        let said = format!("{out}{err}{}", text(logs.0.lock().unwrap().clone()));
        let host = std::fs::read_to_string(self.dir.path().join("host.key")).unwrap_or_default();
        let recovery = self.recovery.to_secret_string();
        let keys = recovery.lines().chain(host.lines()).chain([SECRET]);
        for secret in keys.filter(|k| k.len() > 8 && !k.starts_with('#')) {
            assert!(!said.contains(secret), "a key was printed");
        }
        Ran { code, out, err }
    }

    /// Every file in the backup store and every row, which must agree, by project and id.
    fn stored(&self) -> BTreeMap<(String, String), (Vec<u8>, DbBackup)> {
        let control = self.control();
        let mut out = BTreeMap::new();
        for p in control.list_projects().unwrap() {
            for row in control.list_db_backups(&p.id).unwrap() {
                assert_eq!(row.status, BackupStatus::Complete, "{row:?}");
                let file = self.data().join("db-backups").join(&row.object_key);
                let bytes = std::fs::read(&file).unwrap();
                assert_eq!(bytes.len() as u64, row.size_bytes);
                out.insert((p.id.clone(), row.backup_id.clone()), (bytes, row));
            }
        }
        let files = files(self.backups().root());
        assert_eq!(files.len(), out.len(), "{files:?}");
        out
    }

    /// `project` has database `n` in the store and nothing else, waiting for its owner.
    fn assert_placed(&self, project: &str, tenant: &str, n: u32) -> String {
        assert!(!self.staging().exists());
        let mut of = self.stored();
        of.retain(|(p, _), _| p == project);
        assert_eq!(of.len(), 1, "{project}");
        let ((_, id), (bytes, row)) = of.pop_first().unwrap();
        assert!(bytes == database(project, n), "not {project}'s {n}");
        assert_eq!(row.tenant_id, tenant);
        assert!(row.is_waiting(), "{row:?}");
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        let file = self.backups().committed_path(project, &id).unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(mode(self.backups().root()), 0o700);
        id
    }
}

/// For what the command line can't bring about.
fn placer<'a>(
    l: &New,
    control: &'a Store,
    s3: &'a S3Client,
    opener: &'a Opener,
    interrupt: &'a Interrupt,
    after: &'a dyn Fn(Step) -> anyhow::Result<()>,
) -> Placer<'a> {
    Placer {
        control,
        backups: l.backups(),
        s3,
        opener,
        interrupt,
        now: now_unix(),
        disk: &Free::at,
        after,
    }
}

/// What was typed, with a recovery key or without.
fn again(recovery_key: bool) -> Typed {
    Typed {
        line: "again".into(),
        recovery_key,
    }
}

/// Every file under `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let (mut out, mut dirs) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(d) = dirs.pop() {
        for f in std::fs::read_dir(d).into_iter().flatten() {
            let p = f.unwrap().path();
            let to = if p.is_dir() { &mut dirs } else { &mut out };
            to.push(p);
        }
    }
    out
}
