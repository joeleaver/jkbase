//! A VM's serial-console log on the host (`<run>/<id>/console.log`, Firecracker's stdout/stderr).

use std::fs::File;
use std::path::Path;

/// Start a VM's console log afresh, first keeping the previous VM's as `console.log.prev`. A
/// restart (by the owner or the agent watchdog) or a redeploy used to truncate it, destroying the
/// only record of why the VM it replaced had wedged (2026-12-11). One generation is kept, so a
/// project's console logs stay bounded at two files.
pub(crate) fn fresh(path: &Path) -> std::io::Result<File> {
    match std::fs::rename(path, path.with_extension("log.prev")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    File::create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_one_previous_generation() {
        let dir = std::env::temp_dir().join(format!("jk-console-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("console.log");
        let prev = dir.join("console.log.prev");

        drop(fresh(&log).unwrap()); // first boot: nothing to keep
        assert!(log.exists() && !prev.exists());
        std::fs::write(&log, "boot 1").unwrap();
        drop(fresh(&log).unwrap());
        std::fs::write(&log, "boot 2").unwrap();
        drop(fresh(&log).unwrap());

        assert_eq!(std::fs::read_to_string(&prev).unwrap(), "boot 2");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
