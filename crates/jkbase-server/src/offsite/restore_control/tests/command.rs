//! The command as typed: arguments, standard input, what is printed, exit code.

use super::super::super::restore::cli::Console;
use super::super::super::restore::tests::command::{Logs, private};
use super::super::cli::run_with;
use super::super::interrupt::Interrupt;
use super::*;

const SECRETS: [&str; 2] = ["nightly-secret-5b1d", "hourly-secret-9c7e"];

struct Ran {
    code: i32,
    out: String,
    err: String,
}

/// The new machine's configuration files, as an operator puts them back.
fn configure(l: &Lost) -> PathBuf {
    let at = |name: &str| l.dir.path().join(name);
    for (name, id, secret) in [("n.env", "AK1", SECRETS[0]), ("h.env", "AK2", SECRETS[1])] {
        let text = format!("AWS_ACCESS_KEY_ID={id}\nAWS_SECRET_ACCESS_KEY={secret}\n");
        private(&at(name), &text);
    }
    let text = format!(
        "endpoint = {:?}\nregion = \"test\"\nbucket = {:?}\ncredentials_file = {:?}\n\
         host_key_file = {:?}\nkeeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\n\
         work_dir = {:?}\n[hourly]\nendpoint = {:?}\nbucket = {:?}\ncredentials_file = {:?}\n",
        l.s3.endpoint,
        l.s3.bucket,
        at("n.env"),
        l.host_key(),
        Identity::generate().to_public(),
        l.recovery.to_public(),
        at("work"),
        l.hourly_s3.endpoint,
        l.hourly_s3.bucket,
        at("h.env"),
    );
    private(&at("backup.toml"), &text);
    at("backup.toml")
}

/// Run it; no run may print a key.
async fn run(l: &Lost, more: &[&str], input: &str, terminal: bool) -> Ran {
    let config = configure(l);
    let logs = Logs::default();
    let to = logs.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || to.clone())
        .finish();
    let _logging = tracing::subscriber::set_default(sub);
    let data = l.data();
    let own = [
        "restore-control",
        "--data-dir",
        data.to_str().unwrap(),
        "--backup-config",
        config.to_str().unwrap(),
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
    let code = run_with(argv, &mut console, &Interrupt::default()).await;
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let ran = Ran {
        code,
        out: text(out),
        err: text(err),
    };
    let logged = text(logs.0.lock().unwrap().clone());
    let all = format!("{}{}{logged}", ran.out, ran.err);
    let recovery = l.recovery.to_secret_string();
    let host = std::fs::read_to_string(l.host_key()).unwrap_or_default();
    let keys = recovery.lines().chain(host.lines()).chain(SECRETS);
    for secret in keys.filter(|k| k.len() > 8 && !k.starts_with('#')) {
        assert!(!all.contains(secret), "a key was printed");
    }
    ran
}

fn key_file(l: &Lost, key: &Identity) -> String {
    let p = l.dir.path().join("recovery.key");
    private(&p, &key.to_secret_string());
    p.to_str().unwrap().to_string()
}

#[tokio::test]
async fn copies_are_listed_and_change_nothing() {
    let l = lost().await;
    let r = run(&l, &[], "", false).await;
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(r.out.lines().count(), 1);
    assert!(r.out.contains(&l.copies().await[0].version_id), "{}", r.out);
    assert!(r.out.contains("nightly"), "{}", r.out);
    l.assert_untouched();
    l.s3.state().objects.clear();
    let r = run(&l, &[], "", false).await;
    assert_eq!(r.code, 0);
    assert!(r.out.contains("no copies"), "{}", r.out);
}

#[tokio::test]
async fn a_restore_confirmed_at_a_terminal() {
    let l = lost().await;
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--recovery-key-file", &key];
    let r = run(&l, &args, "yes\n", true).await;
    assert_eq!((r.code, r.out.as_str()), (1, ""));
    assert!(r.err.contains("not confirmed"), "{}", r.err);
    l.assert_untouched();
    let r = run(&l, &args, "restore\n", true).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("1 projects"), "{}", r.err);
    assert!(r.err.contains("does not prove"), "{}", r.err);
    assert!(r.err.contains("is not its own"), "{}", r.err);
    assert!(r.out.contains("which was made now"), "{}", r.out);
    assert!(r.out.contains(&format!("\n  {PROJECT}\n")), "{}", r.out);
    l.assert_restored();
}

#[tokio::test]
async fn the_recovery_key_comes_from_standard_input() {
    let l = lost().await;
    let id = l.copies().await[0].version_id.clone();
    let args = ["--version", &id, "--recovery-key-file", "-"];
    let key = l.recovery.to_secret_string();
    let r = run(&l, &args, &key, false).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("Add --yes"), "{}", r.err);
    l.assert_untouched();
    let args = [&args[..], &["--yes"]].concat();
    let r = run(&l, &args, &key, false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    l.assert_restored();
}

#[tokio::test]
async fn what_is_set_aside_is_said_before_and_after() {
    let l = lost().await;
    Store::open(&l.live()).unwrap();
    std::fs::create_dir_all(l.data().join("hosting/other")).unwrap();
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--recovery-key-file", &key];
    let r = run(&l, &args, "restore\n", true).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("--replace"), "{}", r.err);
    let args = [&args[..], &["--replace"]].concat();
    let r = run(&l, &args, "no\n", true).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("files of 1 projects"), "{}", r.err);
    assert!(r.err.contains("\n  other\n"), "{}", r.err);
    assert!(l.data().join("hosting/other").exists());
    let r = run(&l, &args, "restore\n", true).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let aside = &disk::set_aside(&l.data()).unwrap()[0];
    assert!(r.out.contains(aside.to_str().unwrap()), "{}", r.out);
    assert!(aside.join("hosting/other").exists());

    // Nothing to ask which is whose.
    std::fs::write(l.live(), b"rubble").unwrap();
    let args = [&args[..], &["--yes"]].concat();
    std::fs::create_dir_all(l.data().join("hosting/other")).unwrap();
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 1);
    let args = [&args[..], &["--set-all-aside"]].concat();
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    l.assert_restored();
}

#[tokio::test]
async fn a_key_that_is_not_the_configs_is_refused_before_fetching() {
    let l = lost().await;
    let key = key_file(&l, &Identity::generate());
    let gets = l.s3.state().gets;
    let args = ["--newest", "--yes", "--recovery-key-file", &key];
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("recovery_recipient"), "{}", r.err);
    assert_eq!(l.s3.state().gets, gets);
    l.assert_untouched();
}

#[tokio::test]
async fn a_restore_needs_the_key_and_one_choice() {
    let l = lost().await;
    for args in [
        &["--newest"][..],
        &["--version", "1"],
        &["--newest", "--version", "1", "--recovery-key-file", "-"],
    ] {
        let r = run(&l, args, "", false).await;
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
    }
    l.assert_untouched();
}

#[tokio::test]
async fn a_bucket_that_cannot_be_listed_is_said_and_may_be_left_out() {
    let l = lost().await;
    l.hourly_s3.state().refuse_lists = true;
    let r = run(&l, &[], "", false).await;
    assert_eq!(r.code, 1);
    assert!(r.err.contains("hourly bucket"), "{}", r.err);
    assert!(r.err.contains("--nightly-only"), "{}", r.err);
    let r = run(&l, &["--nightly-only"], "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out.lines().count(), 1);
}
