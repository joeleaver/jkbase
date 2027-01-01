//! Toolchain-image selection, the host-side language sniff, and seal capture.

use super::*;

#[test]
fn seal_capture_follows_the_toolchain_image_not_the_language() {
    // The cargo images, and the Dockerfile layer cache (§6.1).
    for stem in ["rust", "trunk", "jkbuild-function", "dockerfile"] {
        assert!(is_seal_captured_toolchain(Path::new(&format!("/tc/{stem}.ext4"))));
    }
    for stem in ["go", "node", "bun", "python", "default"] {
        assert!(!is_seal_captured_toolchain(Path::new(&format!("/tc/{stem}.ext4"))));
    }
    // A function boots jkbuild-function whatever `language` it declares, so an odd
    // language string can't dodge the capture.
    assert_eq!(
        toolchain_candidates("function", Some("rust 1.95"))[0],
        "jkbuild-function.ext4"
    );
}

#[test]
fn toolchain_candidates_prefer_language_then_jkbuild_then_default() {
    assert_eq!(
        toolchain_candidates("server", Some("bun")),
        [
            "bun.ext4",
            "jkbuild-server.ext4",
            "server.ext4",
            "default.ext4"
        ]
        .map(String::from)
        .to_vec()
    );
    assert_eq!(
        toolchain_candidates("server", None),
        ["jkbuild-server.ext4", "server.ext4", "default.ext4"]
            .map(String::from)
            .to_vec()
    );
    // An empty language string is ignored (no `.ext4` candidate).
    assert_eq!(
        toolchain_candidates("function", Some("")),
        ["jkbuild-function.ext4", "function.ext4", "default.ext4"]
            .map(String::from)
            .to_vec()
    );
    // The collision fix: a Rust *function* must NOT pick the server `rust.ext4` — the
    // language hint is ignored for the function kind (one per-kind image).
    assert_eq!(
        toolchain_candidates("function", Some("rust")),
        ["jkbuild-function.ext4", "function.ext4", "default.ext4"]
            .map(String::from)
            .to_vec(),
        "a function must never select a per-language server toolchain"
    );
    // A STATIC target keys on language like a server (kind != function), so a
    // trunk static site picks `trunk.ext4` first.
    assert_eq!(
        toolchain_candidates("static", Some("trunk")),
        [
            "trunk.ext4",
            "jkbuild-static.ext4",
            "static.ext4",
            "default.ext4"
        ]
        .map(String::from)
        .to_vec()
    );
}

#[test]
fn detect_language_sniffs_bun_and_honours_hint() {
    let dir = std::env::temp_dir().join(format!("jkb-detect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // An explicit hint always wins; an empty hint is ignored.
    assert_eq!(detect_language(TargetKind::Server, &dir, Some("rust")).as_deref(), Some("rust"));
    assert_eq!(detect_language(TargetKind::Server, &dir, Some("")), None);
    // Bare dir → no detection.
    assert_eq!(detect_language(TargetKind::Server, &dir, None), None);

    std::fs::write(dir.join("bun.lock"), "").unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("bun"));
    std::fs::remove_file(dir.join("bun.lock")).unwrap();

    // package.json declaring bun as the package manager also counts.
    std::fs::write(
        dir.join("package.json"),
        r#"{"packageManager":"bun@1.1.34"}"#,
    )
    .unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("bun"));

    // A non-bun package.json sniffs as Node (npm/pnpm/yarn).
    std::fs::write(dir.join("package.json"), r#"{"name":"x"}"#).unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("node"));
    std::fs::remove_file(dir.join("package.json")).unwrap();

    // A Cargo.toml (no JS manifest) sniffs as Rust.
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("rust"));
    std::fs::remove_file(dir.join("Cargo.toml")).unwrap();

    // A go.mod (no manifest above) sniffs as Go; it wins over a stray Python
    // manifest (the compiled language owns a polyglot tree).
    std::fs::write(dir.join("go.mod"), "module x\n").unwrap();
    std::fs::write(dir.join("requirements.txt"), "flask\n").unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("go"));
    std::fs::remove_file(dir.join("go.mod")).unwrap();

    // A Python manifest alone (no go.mod / JS / Cargo) sniffs as Python.
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("python"));
    std::fs::remove_file(dir.join("requirements.txt")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    assert_eq!(detect_language(TargetKind::Server, &dir, None).as_deref(), Some("python"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_function_is_given_a_language_its_builders_take() {
    /// `(name, contents)` of each file in the function's folder.
    type Files = &'static [(&'static str, &'static str)];
    let cases: &[(Files, Option<&str>)] = &[
        (&[("package.json", r#"{"name":"x"}"#)], Some("javascript")),
        (&[("package.json", r#"{"packageManager":"bun@1.1.34"}"#)], Some("javascript")),
        (&[("package.json", "{}"), ("bun.lock", "")], Some("javascript")),
        (&[("Cargo.toml", "")], Some("rust")),
        (&[("Cargo.toml", ""), ("package.json", "{}")], Some("rust")),
        // No builder takes these: left to the VM, which says so.
        (&[("go.mod", "")], None),
        (&[("requirements.txt", "")], None),
        (&[], None),
    ];
    for (files, want) in cases {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in *files {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        let got = detect_language(TargetKind::Function, dir.path(), None);
        assert_eq!(got.as_deref(), *want, "{files:?}");
    }
    let dir = tempfile::tempdir().unwrap();
    let named = detect_language(TargetKind::Function, dir.path(), Some("ts"));
    assert_eq!(named.as_deref(), Some("ts"));
}
