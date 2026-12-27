//! The command as typed: arguments, standard input, what is printed, exit code.

use super::super::cli::{Console, run_with};
use super::super::interrupt::Interrupt;
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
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
    log: String,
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
        let stop = Interrupt::default();
        let logs = Logs::default();
        let to = logs.clone();
        self.run_from(
            more,
            &mut input.as_bytes(),
            terminal,
            &stop,
            move || to.clone(),
            &logs,
        )
        .await
    }

    /// The same, logging to `to`, which is to pass it on to `logs`.
    async fn run_from<W: Write + 'static>(
        &self,
        more: &[&str],
        input: &mut dyn BufRead,
        terminal: bool,
        stop: &Interrupt,
        to: impl Fn() -> W + Send + Sync + 'static,
        logs: &Logs,
    ) -> Ran {
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(to)
            .finish();
        let _logging = crate::test_log::capture(sub);
        let (data, config) = (self.data.to_str().unwrap(), self.config.to_str().unwrap());
        let own = [
            "restore-files",
            "--data-dir",
            data,
            "--backup-config",
            config,
        ];
        let argv = own.iter().chain(more).map(Into::into);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut console = Console {
            input,
            out: &mut out,
            err: &mut err,
            terminal,
            allow_http: true,
        };
        let code = run_with(argv, &mut console, stop).await;
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        let ran = Ran {
            code,
            out: text(out),
            err: text(err),
            log: text(logs.0.lock().unwrap().clone()),
        };
        let all = format!("{}{}{}", ran.out, ran.err, ran.log);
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
    assert!(r.out.contains("made after it was taken"), "{}", r.out);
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

/// As on a new machine: nothing is wrong, so nothing is warned of.
#[tokio::test]
async fn no_store_to_replace_is_no_warning() {
    let h = host().await;
    std::fs::remove_dir_all(h.live()).unwrap();
    let r = h.run(&h.args(&["--yes"]), "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.log.contains("WARN"), "{}", r.log);
    assert!(
        r.log.contains("no store with an index was here"),
        "{}",
        r.log
    );
    assert!(!r.out.contains("The replaced store"), "{}", r.out);
    assert_eq!(contents(&h.live()).await, h.want);
}

/// A signal comes when this is first read, or written to with `at` in it.
struct Signalled {
    stop: Arc<Interrupt>,
    said: Logs,
    logs: Logs,
    at: &'static str,
}

impl Signalled {
    fn hit(&self) {
        self.stop.hit(&mut self.said.clone(), || ()).unwrap();
    }
}

impl Read for Signalled {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        self.hit();
        Ok(0)
    }
}

impl Write for Signalled {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(b).contains(self.at) {
            self.hit();
        }
        self.logs.write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_signal_is_answered_with_how_things_stand() {
    let h = host().await;
    let run = async |args: &[&str], at| {
        let (stop, said, logs) = (
            Arc::new(Interrupt::default()),
            Logs::default(),
            Logs::default(),
        );
        let signalled = {
            let (stop, said, logs) = (stop.clone(), said.clone(), logs.clone());
            move || Signalled {
                stop: stop.clone(),
                said: said.clone(),
                logs: logs.clone(),
                at,
            }
        };
        let input = &mut BufReader::new(signalled());
        let r = h.run_from(args, input, true, &stop, signalled, &logs).await;
        let during = String::from_utf8(said.0.lock().unwrap().clone()).unwrap();
        let mut after = Vec::new();
        stop.hit(&mut after, || ()).unwrap();
        assert_eq!(after, b"", "it is over");
        (r.code, during)
    };
    let (code, said) = run(&h.args(&[]), "nothing").await;
    assert_eq!(
        (code, said.as_str()),
        (1, "\nStopped.\nThis run changed nothing.\n")
    );
    let (code, said) = run(&h.args(&["--yes"]), "copy fetched and checked").await;
    assert_eq!(code, 0);
    assert!(said.contains("isn't finished"), "{said}");
    assert!(said.contains("run the same command again"), "{said}");
    // A list has nothing to say.
    assert_eq!(run(&["--project", PROJECT], "").await, (0, String::new()));
}
