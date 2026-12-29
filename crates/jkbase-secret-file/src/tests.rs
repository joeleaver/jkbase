//! Every refusal, and that none of them (nor `Debug`) shows the value.

use super::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const VALUE: &str = "hunter2-Example_token";

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn file(&self, name: &str, text: impl AsRef<[u8]>, mode: u32) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }
}

/// The refusal's full text, checked not to hold any of the value.
fn refusal<T>(got: Result<T>) -> String {
    let Err(e) = got else {
        panic!("accepted");
    };
    let said = format!("{e:#}\n{e:?}");
    assert!(!said.contains("hunter2"), "{said}");
    said
}

#[test]
fn a_private_file_gives_its_value_without_the_line_end() {
    let dir = Dir::new();
    for (n, end) in ["", "\n", "\r\n", "\n\n", " \n"].iter().enumerate() {
        let path = dir.file(&format!("ok{n}"), format!("{VALUE}{end}"), 0o600);
        assert_eq!(read_secret(&path, "X_FILE").unwrap().expose(), VALUE);
    }
    let tighter = dir.file("ro", VALUE, 0o400);
    assert_eq!(read_secret(&tighter, "X_FILE").unwrap().expose(), VALUE);
}

#[test]
fn a_missing_empty_or_malformed_file_is_refused() {
    let dir = Dir::new();
    let missing = dir.0.path().join("missing");
    let said = refusal(read_secret(&missing, "X_FILE"));
    assert!(
        said.contains("X_FILE") && said.contains("missing"),
        "{said}"
    );
    for (n, blank) in ["", "\n", " \r\n\t"].iter().enumerate() {
        let path = dir.file(&format!("blank{n}"), blank, 0o600);
        assert!(refusal(read_secret(&path, "X_FILE")).contains("is empty"));
    }
    let two = dir.file("two", format!("{VALUE}\n{VALUE}\n"), 0o600);
    assert!(refusal(read_secret(&two, "X_FILE")).contains("one line"));
    let binary = dir.file("binary", [VALUE.as_bytes(), b"\xff"].concat(), 0o600);
    refusal(read_secret(&binary, "X_FILE"));
}

#[test]
fn a_file_open_to_anyone_else_is_refused() {
    let dir = Dir::new();
    for mode in [0o640, 0o604, 0o620, 0o602, 0o644] {
        let path = dir.file(&format!("m{mode:o}"), VALUE, mode);
        let said = refusal(read_secret(&path, "X_FILE"));
        assert!(said.contains("chmod 0600"), "{mode:o}: {said}");
    }
}

/// A symlink is refused even to a good file (it could be pointed anywhere), and a FIFO without
/// waiting for a writer.
#[test]
fn anything_but_a_regular_file_is_refused() {
    let dir = Dir::new();
    let real = dir.file("real", VALUE, 0o600);
    let link = dir.0.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(refusal(read_secret(&link, "X_FILE")).contains("symlink"));

    let sub = dir.0.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refusal(read_secret(&sub, "X_FILE")).contains("not a regular file"));

    let fifo = dir.0.path().join("fifo");
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    assert!(refusal(read_secret(&fifo, "X_FILE")).contains("not a regular file"));
}

#[test]
fn only_root_or_the_server_may_own_it() {
    assert!(owner_trusted(0, 1000));
    assert!(owner_trusted(1000, 1000));
    assert!(owner_trusted(0, 0));
    assert!(!owner_trusted(1001, 1000));
    assert!(!owner_trusted(1000, 0));

    // And the read asks: this test's own file, as a server running as someone else.
    let dir = Dir::new();
    let path = dir.file("f", VALUE, 0o600);
    let owner = std::fs::metadata(&path).unwrap().uid();
    if owner != 0 {
        let said = refusal(read_private_as(&path, "X_FILE", owner + 1));
        assert!(said.contains("owned by root"), "{said}");
    }
}

#[test]
fn one_form_is_used_and_both_are_refused() {
    let dir = Dir::new();
    let path = dir.file("f", format!("{VALUE}\n"), 0o600);
    let given = || Some(Secret::from(VALUE));
    let value = |got: Result<Option<Secret>>| got.unwrap().map(|s| s.expose().to_string());

    assert_eq!(value(resolve("X", given(), None)).as_deref(), Some(VALUE));
    assert_eq!(
        value(resolve("X", None, Some(&path))).as_deref(),
        Some(VALUE)
    );
    assert_eq!(value(resolve("X", None, None)), None);
    let said = refusal(resolve("X", given(), Some(&path)));
    assert!(said.contains("X and X_FILE are both set"), "{said}");

    // A blank value is none: never a token anyone could match, nor a second form.
    let blank = || Some(Secret::from(" "));
    assert_eq!(value(resolve("X", blank(), None)), None);
    assert_eq!(
        value(resolve("X", blank(), Some(&path))).as_deref(),
        Some(VALUE)
    );
}

#[test]
fn debug_never_shows_the_value() {
    let env = EnvSecrets::of(&[("X", VALUE)]);
    let said = format!("{:?} {:#?} {env:?}", Secret::from(VALUE), env.get("X"));
    assert!(!said.contains("hunter2"), "{said}");
}

const TAKE: &str = "secret_file::tests::taking_a_secret_leaves_no_child_with_it";

/// In a process of its own: the environment is shared by every test in this one.
#[test]
fn taking_a_secret_leaves_no_child_with_it() {
    use std::os::unix::ffi::OsStringExt;
    use std::process::Command;
    if std::env::var_os("JKB_TAKE_TEST").is_some() {
        match EnvSecrets::take(&["JKB_TAKE_A", "JKB_TAKE_B"]) {
            Ok(env) => {
                assert_eq!(env.get("JKB_TAKE_A").unwrap().expose(), VALUE);
                assert!(env.get("JKB_TAKE_B").is_none());
            }
            Err(e) => assert_eq!(
                format!("{e:?}").lines().next(),
                Some("JKB_TAKE_A is not valid UTF-8")
            ),
        }
        let left = Command::new("env").output().unwrap().stdout;
        let left = String::from_utf8_lossy(&left);
        assert!(
            left.contains("JKB_TAKE_TEST=") && !left.contains("JKB_TAKE_A"),
            "still there"
        );
        return;
    }
    let not_utf8 = std::ffi::OsString::from_vec([VALUE.as_bytes(), b"\xff"].concat());
    for value in [VALUE.into(), not_utf8] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TAKE, "--nocapture"])
            .env("JKB_TAKE_TEST", "1")
            .env("JKB_TAKE_A", value)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
    }
}
