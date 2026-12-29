//! `jkbase-server restore-files` as a process: that `main` hands over to it, and its exit codes.
//! What it does is tested beside the code (`jkbase-offsite`'s `restore/tests`).

use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jkbase-server"))
        .arg("restore-files")
        .args(args)
        .env_remove("JKBASE_BACKUP_CONFIG")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn the_process_exits_as_the_command_does() {
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("--abandon"));

    let bad = run(&["--project", "p"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("--backup-config"));

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_str().unwrap();
    let args = [
        "--project",
        "p",
        "--backup-config",
        "/none",
        "--data-dir",
        data,
    ];
    let refused = run(&args);
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("Error: no control store"), "{err}");
}
