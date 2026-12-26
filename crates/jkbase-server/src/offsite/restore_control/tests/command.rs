//! The command as typed: arguments, standard input, what is printed, exit code.

use super::super::super::restore::cli::Console;
use super::super::super::restore::interrupt::Interrupt;
use super::super::super::restore::tests::command::{Logs, private};
use super::super::cli::run_with;
use super::super::ending::UNTOUCHED;
use super::*;
use jkbase_backup::ItemKind;
use jkbase_common::disk_backup::PRICING;
use jkbase_control::store::SentObject;
use std::io::ErrorKind;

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
    let mut out = Vec::new();
    let mut ran = run_to(l, more, input, terminal, &mut out).await;
    ran.out = String::from_utf8(out).unwrap();
    assert_no_key(l, &ran.out);
    ran
}

fn assert_no_key(l: &Lost, text: &str) {
    let recovery = l.recovery.to_secret_string();
    let host = std::fs::read_to_string(l.host_key()).unwrap_or_default();
    let keys = recovery.lines().chain(host.lines()).chain(SECRETS);
    for secret in keys.filter(|k| k.len() > 8 && !k.starts_with('#')) {
        assert!(!text.contains(secret), "a key was printed");
    }
}

async fn run_to(
    l: &Lost,
    more: &[&str],
    input: &str,
    terminal: bool,
    out: &mut dyn std::io::Write,
) -> Ran {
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
    let (mut input, mut err) = (input.as_bytes(), Vec::new());
    let mut console = Console {
        input: &mut input,
        out,
        err: &mut err,
        terminal,
        allow_http: true,
    };
    let code = run_with(argv, &mut console, &Interrupt::default()).await;
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let ran = Ran {
        code,
        out: String::new(),
        err: text(err),
    };
    let logged = text(logs.0.lock().unwrap().clone());
    assert_no_key(l, &format!("{}{logged}", ran.err));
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
    assert!(r.err.ends_with("Error: not confirmed\n"), "{}", r.err);
    l.assert_only_held();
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
    l.assert_only_held();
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
    assert!(
        r.err
            .contains("slow tier is deleted there once the hold is lifted"),
        "{}",
        r.err
    );
    assert!(!r.err.contains("not deleted"), "{}", r.err);
    assert!(l.data().join("hosting/other").exists());
    let r = run(&l, &args, "restore\n", true).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let aside = &disk::set_aside(&l.data()).unwrap()[0];
    assert!(r.out.contains(aside.to_str().unwrap()), "{}", r.out);
    assert!(
        r.out
            .contains("slow tier is deleted there once the hold is lifted"),
        "{}",
        r.out
    );
    assert!(r.out.contains("may have the only keys to it"), "{}", r.out);
    let hold = std::fs::read_to_string(l.hold()).unwrap();
    assert!(hold.contains("set-aside-* directory"), "{hold}");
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
    // How things stand, then the error.
    let (ending, error) = r.err.split_once("\n\nError: ").unwrap();
    assert!(error.contains("recovery_recipient"), "{error}");
    assert!(ending.starts_with("\nNothing is restored: this machine has no control store. Don't"));
    assert!(ending.ends_with("\"If it stops halfway\"."), "{ending}");
    assert_eq!(l.s3.state().gets, gets);
    l.assert_only_held();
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

/// The lists name what comes back or can be made again; what can't must be said too.
#[tokio::test]
async fn the_report_says_that_files_on_app_disks_are_lost() {
    let l = lost().await;
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--yes", "--recovery-key-file", &key];
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let lost = r
        .out
        .find("Files that a server app wrote to its own disk are lost for good if no copy");
    let lists = r.out.find("must be deployed again");
    assert!(lists.is_some() && lists < lost, "{}", r.out);
    // Not known, so not claimed of any one, nor denied.
    assert!(
        r.out
            .contains("Which projects without a copy had such files is not recorded")
    );
    let none = "0 projects have a copy of their app's disk, for restore-disk:\n";
    assert!(r.out.contains(none), "{}", r.out);
    assert!(!r.out.contains("only with --record"), "{}", r.out);
}

/// Which disks can come back, unasked or not; and that they go first.
#[tokio::test]
async fn the_report_names_the_projects_with_disk_copies() {
    let (u, want, files) = before().await;
    let control = &u.r.control;
    for id in ["copied", "found-bad", "turned-off", "none-yet"] {
        u.r.add_project(id, "tenant");
        let p = control.get_project(id).unwrap().unwrap();
        let generation = p.generation.clone().unwrap();
        let price = Some(PRICING.micro_usd_per_gb_month);
        control.set_disk_backup(id, &generation, price).unwrap();
        if id == "none-yet" {
            continue;
        }
        let items = control.live_backup_items(&p).unwrap();
        let disk = items.iter().find(|(_, i)| i.kind == ItemKind::Disk);
        let disk = disk.unwrap().0;
        control.set_backup_item_noted(&disk, false).unwrap();
        let record = SentObject {
            name: format!("of-{id}"),
            version_id: "1".into(),
        };
        let mut main = files.main.clone().unwrap();
        (main.file_id, main.data_size) = (id.into(), 4096);
        control
            .record_disk_copy(&disk, record.clone(), now_unix(), main, 1)
            .unwrap();
        match id {
            "found-bad" => control
                .record_copy_verdict(&record.name, "1", false, now_unix())
                .map(drop)
                .unwrap(),
            "turned-off" => control
                .set_disk_backup(id, &generation, None)
                .map(drop)
                .unwrap(),
            _ => {}
        }
    }
    send(&u, &u.r.sender, Some(now_unix())).await;
    let l = lose(u, want, files);
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--yes", "--recovery-key-file", &key];
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let lists = "1 projects have a copy of their app's disk, for restore-disk:\n  copied\n\
        2 projects have copies of their app's disk that restore-disk takes only with --record, as \
        their backups were turned off or none is known to be sound:\n  found-bad\n  turned-off\n";
    assert!(r.out.contains(lists), "{}", r.out);
    let order = "Run restore-disk before restore-db";
    assert!(r.out.contains(order), "{}", r.out);
}

/// An old copy knows of no later one's projects or copies: that it lists none proves nothing.
#[tokio::test]
async fn the_report_says_what_it_cannot_know() {
    let l = lost().await;
    let key = key_file(&l, &l.recovery);
    let args = ["--yes", "--recovery-key-file", &key];
    let r = run(&l, &[&args[..], &["--newest"]].concat(), "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let known = "That is what this control store knew when it was taken, 2";
    assert!(r.out.contains(known), "{}", r.out);
    assert!(r.out.contains("may have copies all the same"), "{}", r.out);
    assert!(!r.out.contains("uploaded after this one"), "{}", r.out);

    let old = l.copies().await[0].version_id.clone();
    {
        let mut s = l.s3.state();
        let versions = s.objects.get_mut(CONTROL_STORE).unwrap();
        let mut later = versions[0].clone();
        later.id = "later".into();
        later.last_modified += 1;
        versions.push(later);
    }
    let version = ["--version", &old, "--replace"];
    let r = run(&l, &[&args[..], &version].concat(), "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let later = "1 copies of the control store were uploaded after this one";
    assert!(r.out.contains(later), "{}", r.out);
    let unless = "Not if you chose this one because a newer one was damaged or refused.";
    assert!(r.out.contains(unless), "{}", r.out);
}

/// Nobody reads the report, but the restore is done, and said to be.
#[tokio::test]
async fn a_report_that_cannot_be_printed_is_no_failed_restore() {
    struct Closed;
    impl std::io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let l = lost().await;
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--yes", "--recovery-key-file", &key];
    let r = run_to(&l, &args, "", false, &mut Closed).await;
    assert_eq!(r.code, 1);
    assert!(
        r.err
            .contains("\nThe restored control store is in place and whole"),
        "{}",
        r.err
    );
    assert!(r.err.contains("Error: printing the report"), "{}", r.err);
    assert!(!r.err.contains("Nothing is restored"), "{}", r.err);
    l.assert_restored();
    let args = [&args[..], &["--replace"]].concat();
    let r = run(&l, &args, "", false).await;
    assert!(r.out.contains("Restored the control store"), "{}", r.out);
}

#[tokio::test]
async fn an_error_before_the_machine_is_looked_at_says_so() {
    let l = lost().await;
    let key = key_file(&l, &l.recovery);
    let args = ["--newest", "--recovery-key-file", &key, "--domain", "x"];
    let gone = l.dir.path().join("gone");
    std::fs::rename(l.data(), &gone).unwrap();
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 1);
    let want = format!("\n{UNTOUCHED}\n\nError: data dir ");
    assert!(r.err.starts_with(&want), "{}", r.err);
}

/// A run over the server's own store is cut off once the new one is in place; the next one keeps
/// that new one. Both are named, and which it was that a cut-off run replaced.
#[tokio::test]
async fn every_store_kept_is_named() {
    let l = lost().await;
    let old = Store::open(&l.live()).unwrap();
    old.record_control_store_sent(4242, "v1").unwrap();
    drop(old);
    super::crash::crash(&l, Step::Installed, true).await;
    let first = install::all_kept(&l.data()).unwrap().remove(0);
    let key = key_file(&l, &l.key());
    let args = [
        "--newest",
        "--yes",
        "--replace",
        "--recovery-key-file",
        &key,
    ];
    let r = run(&l, &args, "", false).await;
    assert_eq!(r.code, 0, "{}", r.err);
    let mut kept = install::all_kept(&l.data()).unwrap();
    kept.retain(|p| *p != first);
    let second = kept.remove(0);
    assert!(kept.is_empty());
    let want = format!(
        "The one that was here is kept: {}\nKept by earlier runs. If one was cut off, the server's \
         own is among these:\n  {}\n",
        second.display(),
        first.display()
    );
    assert!(r.out.contains(&want), "{}", r.out);
    let first = Store::open(&first).unwrap();
    assert_eq!(first.control_store_sent_unix().unwrap(), Some(4242));
}
