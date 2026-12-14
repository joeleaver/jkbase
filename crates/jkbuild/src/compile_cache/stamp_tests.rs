use super::*;

fn write(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn the_stamp_moves_with_the_compiler_and_targets() {
    let d = tempfile::tempdir().unwrap();
    let (ws, home) = (d.path().join("ws"), d.path().join("home"));
    std::fs::create_dir_all(&ws).unwrap();
    let a = compose("rustc 1.90.0", &[], &ws, &ws, &home).unwrap();
    assert_eq!(a, compose("rustc 1.90.0", &[], &ws, &ws, &home).unwrap(), "deterministic");
    assert_ne!(a, compose("rustc 1.91.0", &[], &ws, &ws, &home).unwrap());
    assert_ne!(a, compose("rustc 1.90.0", &["wasm32-unknown-unknown"], &ws, &ws, &home).unwrap());
}

/// The safety property: a re-vendored crate whose version didn't change still changes the stamp.
#[test]
fn a_vendored_source_change_changes_the_stamp() {
    let d = tempfile::tempdir().unwrap();
    let (ws, home) = (d.path().join("ws"), d.path().join("home"));
    let app = ws.join("app");
    write(
        &ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"v\"\n[source.v]\ndirectory = \"vendor\"\n",
    );
    write(&ws.join("vendor/dep/src/lib.rs"), "pub fn f() {}");
    std::fs::create_dir_all(&app).unwrap();
    let before = compose("rustc", &[], &ws, &app, &home).unwrap();
    assert!(before.contains("vendored "), "{before}");
    write(&ws.join("vendor/dep/src/lib.rs"), "pub fn f() { evil() }");
    assert_ne!(before, compose("rustc", &[], &ws, &app, &home).unwrap());
}

#[test]
fn config_files_outside_the_workspace_are_not_read_but_cargo_home_is() {
    let d = tempfile::tempdir().unwrap();
    let (ws, home) = (d.path().join("ws"), d.path().join("home"));
    std::fs::create_dir_all(&ws).unwrap();
    let base = compose("rustc", &[], &ws, &ws, &home).unwrap();
    write(&d.path().join(".cargo/config.toml"), "[build]\n");
    assert_eq!(base, compose("rustc", &[], &ws, &ws, &home).unwrap());
    write(&home.join("config.toml"), "[source.x]\nlocal-registry = \"reg\"\n");
    write(&d.path().join("reg/index"), "x");
    let with_home = compose("rustc", &[], &ws, &ws, &home).unwrap();
    assert_ne!(base, with_home);
    // `$CARGO_HOME`-relative paths resolve against its parent, like any config file's.
    write(&d.path().join("reg/index"), "y");
    assert_ne!(with_home, compose("rustc", &[], &ws, &ws, &home).unwrap());
}

#[test]
fn tree_hash_sees_mode_links_and_absence() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t");
    assert_eq!(tree_hash(&t).unwrap(), tree_hash(&d.path().join("u")).unwrap(), "both absent");
    write(&t.join("a"), "x");
    let h1 = tree_hash(&t).unwrap();
    std::fs::set_permissions(t.join("a"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h2 = tree_hash(&t).unwrap();
    assert_ne!(h1, h2);
    std::os::unix::fs::symlink("a", t.join("l")).unwrap();
    let h3 = tree_hash(&t).unwrap();
    assert_ne!(h2, h3);
    std::fs::remove_file(t.join("l")).unwrap();
    std::os::unix::fs::symlink("b", t.join("l")).unwrap();
    assert_ne!(h3, tree_hash(&t).unwrap());
}

#[test]
fn unparseable_config_names_no_dirs() {
    assert!(vendored_dirs(b"not = [toml").is_empty());
    assert!(vendored_dirs(b"[source]\nx = 1\n").is_empty());
    assert_eq!(
        vendored_dirs(b"[source.a]\ndirectory = \"v\"\n[source.b]\nlocal-registry = \"r\"\n"),
        vec![PathBuf::from("r"), PathBuf::from("v")]
    );
}
