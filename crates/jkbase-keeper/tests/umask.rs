//! Alone in its process, as the umask is the whole process's.

use std::os::unix::fs::PermissionsExt;

/// The server reads reports by their group: whatever umask the keeper was started with.
#[test]
fn a_file_has_its_mode_under_any_umask() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("x");
    // SAFETY: umask has no preconditions and cannot fail.
    unsafe { libc::umask(0o077) };
    jkbase_keeper::notes::replace(&path, 0o640, b"x").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
}
