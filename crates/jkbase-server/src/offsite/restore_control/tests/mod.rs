//! Real copies of a real control store, from in-process versioned buckets onto an empty data dir,
//! with made-up data and keys. The machine they came from is gone: only the buckets and the
//! recovery key are left of it.

mod command;
mod crash;
mod refuse;
mod replace;
mod round_trip;

use super::super::now_unix;
use super::super::restore::live_seq;
use super::super::restore::room::{SPARE_BYTES, on_disk};
use super::super::restore::tests::{Contents, Up, contents, up};
use super::fetch::MAX_AGE_GAP;
use super::*;
use crate::slow_remote::provider_check::NEW_HOST_HOLD;
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::Sender;
use jkbase_backup::names::CONTROL_STORE;
use jkbase_control::store::{BackupCopy, CopySchedule, DataKeyState, stamp_snapshot};
use jkbase_seal::{DataKey, ObjectId};
use std::os::unix::fs::PermissionsExt;

const PROJECT: &str = super::super::files_send::tests::PROJECT;

/// What outlives the lost machine, and an empty new one.
struct Lost {
    dir: tempfile::TempDir,
    s3: FakeS3,
    hourly_s3: FakeS3,
    slow_s3: FakeS3,
    recovery: Identity,
    /// The project's data key.
    key: DataKey,
    /// Its files as the copy `files` has them.
    want: Contents,
    files: BackupCopy,
}

/// Send `u`'s control store as it is now, taken at `taken` by its own account.
async fn send(u: &Up, to: &Sender, taken: Option<u64>) -> String {
    let path = u.work().join("snapshot");
    u.r.control.snapshot_to(&path).unwrap();
    if let Some(t) = taken {
        stamp_snapshot(&path, t).unwrap();
    }
    let put = to.send_control_store(&path).await.unwrap();
    std::fs::remove_file(path).unwrap();
    put.version_id
}

/// A project with local and slow-tier files, copied, and its control store, not yet.
async fn before() -> (Up, Contents, BackupCopy) {
    let mut u = up().await;
    u.put_sent(&["a", "b"]).await;
    u.put_moved("cold", b"in the slow tier").await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    u.r.control
        .record_index_backup_confirmed(PROJECT, copy.index_seq.unwrap())
        .unwrap();
    (u, want, copy)
}

/// Lose the machine.
fn lose(u: Up, want: Contents, files: BackupCopy) -> Lost {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("data")).unwrap();
    Lost {
        dir,
        key: u.r.confirm_key(),
        s3: u.r.s3,
        hourly_s3: u.hourly_s3,
        slow_s3: u.slow_s3,
        recovery: u.recovery,
        want,
        files,
    }
}

/// What a test may ask for other than the usual.
struct Ask<'a> {
    replace: bool,
    set_all_aside: bool,
    accept_age: bool,
    confirm: &'a dyn Fn(&SnapshotFacts, &[String]) -> Result<()>,
    disk: &'a dyn Fn(&Path) -> Result<Free>,
    interrupt: Option<&'a Interrupt>,
    after: &'a dyn Fn(Step) -> Result<()>,
}

/// The usual case: one nightly copy.
async fn lost() -> Lost {
    let (u, want, files) = before().await;
    send(&u, &u.r.sender, Some(now_unix())).await;
    lose(u, want, files)
}

/// Every file under `dir` and what is in it, but for `but` at its top.
fn tree(dir: &Path, but: &[&str]) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for f in std::fs::read_dir(&d).unwrap() {
            let p = f.unwrap().path();
            let rel = p.strip_prefix(dir).unwrap().to_path_buf();
            if but.iter().any(|b| rel == Path::new(b)) {
                continue;
            }
            if p.is_dir() {
                dirs.push(p);
            } else {
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn same(a: &DataKey, b: &DataKey) -> bool {
    let id = ObjectId::from_bytes([7; 16]);
    a.object_key(&id) == b.object_key(&id)
}

impl Lost {
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn live(&self) -> PathBuf {
        self.data().join("jkbase.redb")
    }

    fn host_key(&self) -> PathBuf {
        self.dir.path().join("host.key")
    }

    fn hold(&self) -> PathBuf {
        self.data().join("objectstore").join(NEW_HOST_HOLD)
    }

    fn key(&self) -> Identity {
        Identity::from_file_text(&self.recovery.to_secret_string()).unwrap()
    }

    async fn copies(&self) -> Vec<ControlCopy> {
        copies::list(&self.s3.client(), Some(&self.hourly_s3.client()))
            .await
            .unwrap()
    }

    /// Restore the newest copy, `change` made to the request.
    async fn run<'a>(&self, change: impl FnOnce(&mut Ask<'a>)) -> Result<Report> {
        self.run_with(self.key(), change).await
    }

    async fn run_with<'a>(
        &self,
        key: Identity,
        change: impl FnOnce(&mut Ask<'a>),
    ) -> Result<Report> {
        let copy = copies::pick(self.copies().await, None)?;
        let s3 = match copy.schedule {
            CopySchedule::Nightly => self.s3.client(),
            CopySchedule::Hourly => self.hourly_s3.client(),
        };
        let mut ask = Ask {
            replace: false,
            set_all_aside: false,
            accept_age: false,
            confirm: &|_, _| Ok(()),
            disk: &Free::at,
            interrupt: None,
            after: &|_| Ok(()),
        };
        change(&mut ask);
        let idle = Interrupt::default();
        let after = |s| {
            self.assert_step(s);
            (ask.after)(s)
        };
        let req = Request {
            data_dir: &self.data(),
            s3: &s3,
            copy: &copy,
            host_key_file: &self.host_key(),
            replace: ask.replace,
            set_all_aside: ask.set_all_aside,
            accept_age: ask.accept_age,
            now: now_unix(),
            confirm: ask.confirm,
            disk: ask.disk,
            interrupt: ask.interrupt.unwrap_or(&idle),
            after: &after,
        };
        restore(req, key).await
    }

    /// Restore exactly `copy`.
    async fn restore_copy(
        &self,
        copy: &ControlCopy,
        s3: &S3Client,
        replace: bool,
    ) -> Result<Report> {
        let req = Request {
            data_dir: &self.data(),
            s3,
            copy,
            host_key_file: &self.host_key(),
            replace,
            set_all_aside: false,
            accept_age: false,
            now: now_unix(),
            confirm: &|_, _| Ok(()),
            disk: &Free::at,
            interrupt: &Interrupt::default(),
            after: &|s| {
                self.assert_step(s);
                Ok(())
            },
        };
        restore(req, self.key()).await
    }

    fn root(&self, project: &str) -> PathBuf {
        self.data().join("objectstore").join(project)
    }

    /// At every step staging is ours alone. And before the restored store can go live, the hold is
    /// up and the index its project had is there: a server started a moment after would delete
    /// slow-tier copies, or number from zero.
    fn assert_step(&self, at: Step) {
        let staging = self.data().join(STAGING);
        let mode = staging.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{at:?}");
        if !matches!(at, Step::Guarded | Step::Kept | Step::Installed) {
            return;
        }
        assert!(self.hold().exists(), "no hold at {at:?}");
        let staged = staging.join(install::LIVE);
        let at_now = if staged.exists() { staged } else { self.live() };
        let s = Store::open(&at_now).unwrap();
        if !files_copies(&s, PROJECT).unwrap().is_empty() {
            let index = ObjectStore::index_path(&self.root(PROJECT));
            assert!(index.exists(), "no index at {at:?}");
        }
    }

    /// A refused restore: why, having left the machine as empty as it was.
    async fn refused<'a>(&self, change: impl FnOnce(&mut Ask<'a>)) -> String {
        let e = format!("{:#}", self.run(change).await.unwrap_err());
        self.assert_untouched();
        e
    }

    fn assert_untouched(&self) {
        let left: Vec<_> = std::fs::read_dir(self.data()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(!self.host_key().exists(), "a host key was made");
    }

    /// The control store is live, whole, and the project's key opens with this host's.
    fn assert_restored(&self) -> Store {
        assert!(!self.data().join(STAGING).exists());
        assert!(self.hold().exists());
        let control = Store::open(&self.live()).unwrap();
        let host = HostKey::load(&self.host_key()).unwrap();
        let g = control.project_generation(PROJECT).unwrap().unwrap();
        match control.project_data_key(PROJECT, &g, &host).unwrap() {
            DataKeyState::Confirmed { key, .. } => assert!(same(&key, &self.key)),
            _ => panic!("the project's key isn't confirmed"),
        }
        control
    }
}
