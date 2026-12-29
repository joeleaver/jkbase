//! `jkbase-mail --capabilities`, as the check before each start asks it (docs/start-check.md).

#[test]
fn says_what_it_can_do_with_no_configuration() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_jkbase-mail"))
        .arg("--capabilities")
        .env_clear()
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // A name is added by the PR that makes the thing work, and here with it.
    let want = "jkbase-capabilities v1\nmailboxes\nend 1\n";
    assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
}
