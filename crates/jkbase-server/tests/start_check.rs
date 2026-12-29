//! What the check before each start (docs/start-check.md) asks of the `jkbase-server` binary.

use jkbase_common::needs::MAILBOXES;
use jkbase_control::store::{NEEDS_FILE, Store};
use std::process::{Command, Output};

fn server(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jkbase-server"))
        .args(args)
        .env_clear()
        .output()
        .unwrap()
}

#[test]
fn says_what_it_can_do_with_no_configuration() {
    let out = server(&["--capabilities"]);
    assert!(out.status.success(), "{out:?}");
    // A name is added by the PR that makes the thing work, and here with it.
    let want = "jkbase-capabilities v1\nmailboxes\nplatform-mail-domain\nend 2\n";
    assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
}

#[test]
fn writes_a_damaged_list_again() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_str().unwrap();
    // No store: an empty list would be a lie.
    assert!(
        !server(&["write-needs", "--data-dir", data])
            .status
            .success()
    );
    let file = dir.path().join(NEEDS_FILE);
    assert!(!file.exists());

    let store = Store::open(&dir.path().join("jkbase.redb")).unwrap();
    store.add_need(&file, &MAILBOXES, 1).unwrap();
    drop(store);
    std::fs::write(&file, "\0").unwrap();
    let out = server(&["write-needs", "--data-dir", data]);
    assert!(out.status.success(), "{out:?}");
    let list = std::fs::read_to_string(&file).unwrap();
    assert_eq!(list, "jkbase-needs v1\nmailboxes server,edge\nend 1\n");
}
