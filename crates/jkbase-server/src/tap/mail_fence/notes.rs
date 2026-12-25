//! Which slots a mail VM may have left rules in: a file for each, written before the first rule and
//! removed once none is left. In `/run`, because it is gone when the rules are: after a reboot.

use anyhow::{Context, Result};
use std::io::ErrorKind;
use std::path::Path;

pub(in crate::tap) const DIR: &str = "/run/jkbase-mail-slots";

pub(super) fn write(dir: &Path, octet: u8) -> Result<()> {
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(octet.to_string()), ""))
        .with_context(|| format!("note in {} that a mail VM has slot {octet}", dir.display()))
}

/// Anything but a certain no is a yes.
pub(super) fn may_have(dir: &Path, octet: u8) -> bool {
    !matches!(dir.join(octet.to_string()).try_exists(), Ok(false))
}

pub(super) fn remove(dir: &Path, octet: u8) -> Result<()> {
    match std::fs::remove_file(dir.join(octet.to_string())) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove the note of slot {octet}"))
        }
        _ => Ok(()),
    }
}
