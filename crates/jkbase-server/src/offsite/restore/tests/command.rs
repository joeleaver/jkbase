//! The command as typed: arguments, standard input, what is printed, exit code.

use super::super::cli::{Console, run_with};
use super::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

const SECRETS: [&str; 2] = ["nightly-secret-5b1d", "hourly-secret-9c7e"];

/// A stopped host with its configuration files, and no store open.
struct Host {
    dir: tempfile::TempDir,
    data: PathBuf,
    config: PathBuf,
    recovery: String,
    copy: BackupCopy,
    s3: FakeS3,
    _hourly_s3: FakeS3,
    part: String,
    want: Contents,
    old: Contents,
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

pub(in crate::offsite) fn private(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

async fn host() -> Host {
    let mut u = up().await;
    u.put_sent(&["a", "b"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    u.put_sent(&["since"]).await;
    let d = u.stop();
    let old = contents(&d.live()).await;
    let part = d.part_name("b");
    let at = |name: &str| d._dir.path().join(name);
    for (name, id, secret) in [("n.env", "AK1", SECRETS[0]), ("h.env", "AK2", SECRETS[1])] {
        let text = format!("AWS_ACCESS_KEY_ID={id}\nAWS_SECRET_ACCESS_KEY={secret}\n");
        private(&at(name), &text);
    }
    let config = at("backup.toml");
    let text = format!(
        "endpoint = {:?}\nregion = \"test\"\nbucket = {:?}\ncredentials_file = {:?}\n\
         host_key_file = {:?}\nkeeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\n\
         work_dir = {:?}\n[hourly]\nendpoint = {:?}\nbucket = {:?}\ncredentials_file = {:?}\n",
        d.s3.endpoint,
        d.s3.bucket,
        at("n.env"),
        at("host.key"),
        Identity::generate().to_public(),
        d.recovery.to_public(),
        d.work,
        d.hourly_s3.endpoint,
        d.hourly_s3.bucket,
        at("h.env"),
    );
    private(&config, &text);
    drop(d.control);
    std::fs::rename(d._dir.path().join("ctl.redb"), d.data.join("jkbase.redb")).unwrap();
    Host {
        data: d.data,
        config,
        recovery: d.recovery.to_secret_string().to_string(),
        copy,
        s3: d.s3,
        _hourly_s3: d.hourly_s3,
        part,
        want,
        old,
        dir: d._dir,
    }
}

#[derive(Clone, Default)]
pub(in crate::offsite) struct Logs(pub(in crate::offsite) Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Host {
    /// Run it with `more` arguments; `terminal`: `input` is typed at one. No run may print a key.
    async fn run(&self, more: &[&str], input: &str, terminal: bool) -> Ran {
        let logs = Logs::default();
        let to = logs.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || to.clone())
            .finish();
        let _logging = tracing::subscriber::set_default(sub);
        let (data, config) = (self.data.to_str().unwrap(), self.config.to_str().unwrap());
        let own = [
            "restore-files",
            "--data-dir",
            data,
            "--backup-config",
            config,
        ];
        let argv = own.iter().chain(more).map(Into::into);
        let (mut input, mut out, mut err) = (input.as_bytes(), Vec::new(), Vec::new());
        let mut console = Console {
            input: &mut input,
            out: &mut out,
            err: &mut err,
            terminal,
            allow_http: true,
        };
        let code = run_with(argv, &mut console).await;
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        let ran = Ran {
            code,
            out: text(out),
            err: text(err),
        };
        let all = format!(
            "{}{}{}",
            ran.out,
            ran.err,
            text(logs.0.lock().unwrap().clone())
        );
        let host_key = std::fs::read_to_string(self.dir.path().join("host.key")).unwrap();
        let keys = [&host_key, &self.recovery].map(|k| {
            let lines = k.lines().filter(|l| !l.starts_with('#') && l.len() > 8);
            lines.collect::<Vec<_>>()
        });
        assert!(keys.iter().all(|k| !k.is_empty()));
        for secret in keys.iter().flatten().chain(&SECRETS) {
            assert!(!all.contains(secret), "a key was printed");
        }
        ran
    }

    fn live(&self) -> PathBuf {
        self.data.join("objectstore").join(PROJECT)
    }

    fn args<'a>(&'a self, more: &[&'a str]) -> Vec<&'a str> {
        let mut v = vec!["--project", PROJECT, "--record", &self.copy.record.name];
        v.extend(more);
        v
    }
}

#[tokio::test]
async fn copies_are_listed_and_change_nothing() {
    let h = host().await;
    let r = h.run(&["--project", PROJECT], "", false).await;
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(r.out.lines().count(), 1);
    assert!(r.out.starts_with(&h.copy.record.name), "{}", r.out);
    assert!(r.out.contains("nightly, not checked"), "{}", r.out);
    let r = h.run(&["--project", "other"], "", false).await;
    assert_eq!(r.code, 0);
    assert!(r.out.contains("No copies"), "{}", r.out);
    assert_eq!(contents(&h.live()).await, h.old);
}

#[tokio::test]
async fn a_restore_confirmed_at_a_terminal_prints_its_report() {
    let h = host().await;
    let r = h.run(&h.args(&[]), "proj\n", true).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains(" min ago"), "{}", r.err);
    assert!(
        r.err.contains("will be missing from the live store"),
        "{}",
        r.err
    );
    assert!(r.err.contains("Type the project's id"), "{}", r.err);
    assert!(r.out.starts_with("Restored 2 objects.\n"), "{}", r.out);
    let replaced = r.out.split("The replaced store is in ").nth(1).unwrap();
    let replaced = Path::new(replaced.split(". Delete it").next().unwrap());
    assert_eq!(contents(replaced).await, h.old);
    assert_eq!(contents(&h.live()).await, h.want);
}

#[tokio::test]
async fn the_recovery_key_comes_from_standard_input() {
    let h = host().await;
    let args = h.args(&["--recovery-key-file", "-", "--yes"]);
    let r = h.run(&args, "not a key\n", false).await;
    assert_eq!((r.code, r.out.as_str()), (1, ""));
    assert!(
        r.err.contains("the recovery key on standard input"),
        "{}",
        r.err
    );
    let r = h.run(&args, &h.recovery, false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    // Told what is lost, even when not asked.
    assert!(r.err.contains("will be missing"), "{}", r.err);
    assert!(!r.err.contains("Type the project's id"), "{}", r.err);
    assert_eq!(contents(&h.live()).await, h.want);
}

#[tokio::test]
async fn nothing_is_touched_without_a_yes() {
    let h = host().await;
    for (input, terminal, why) in [
        ("proj\n", false, "Add --yes"),
        ("y\n", true, "not confirmed"),
        ("", true, "not confirmed"),
    ] {
        let r = h.run(&h.args(&[]), input, terminal).await;
        assert_eq!((r.code, r.out.as_str()), (1, ""));
        assert!(r.err.contains(why), "{}", r.err);
        assert!(!h.data.join("objectstore-restore").exists());
        assert_eq!(contents(&h.live()).await, h.old);
    }
}

#[tokio::test]
async fn refusals_say_why_and_exit_nonzero() {
    let h = host().await;
    let r = h.run(&["--record", "x"], "", false).await;
    assert_eq!(r.code, 2);
    assert!(r.err.contains("--project"), "{}", r.err);
    let r = h.run(&h.args(&["--abandon"]), "", false).await;
    assert_eq!(r.code, 2);
    let r = h.run(&["--project", PROJECT, "--abandon"], "", false).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no restore is unfinished"), "{}", r.err);
    lose(&h.s3, &h.part);
    let r = h.run(&h.args(&["--yes"]), "", false).await;
    assert_eq!(r.code, 1);
    assert!(
        r.out.contains("1 objects can't be restored:\n  bkt/\"b\""),
        "{}",
        r.out
    );
    assert!(r.out.contains("--allow-missing"), "{}", r.out);
    assert!(r.err.contains("Error: 1 objects"), "{}", r.err);
    assert_eq!(contents(&h.live()).await, h.old);
    let r = h
        .run(&h.args(&["--yes", "--allow-missing"]), "", false)
        .await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("1 objects left out"), "{}", r.out);
}

#[tokio::test]
async fn an_unfinished_restore_is_ended_by_the_command() {
    let h = host().await;
    let store = Store::open(&h.data.join("jkbase.redb")).unwrap();
    let nightly = h.s3.client();
    let from = Sources {
        nightly: &nightly,
        hourly: None,
        slow: None,
    };
    let key = Opener::Host(HostKey::load(&h.dir.path().join("host.key")).unwrap());
    let req = Request {
        crash_after: Some(Step::Marked),
        ..request(&h.copy)
    };
    restore(&store, &h.data, from, &key, req).await.unwrap_err();
    drop(store);
    let r = h.run(&["--project", PROJECT, "--abandon"], "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("It had changed nothing live."), "{}", r.out);
    assert_eq!(contents(&h.live()).await, h.old);
}
