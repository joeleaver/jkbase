//! [`NEW_HOST_HOLD`]: what keeps the slow tier from deleting copies while the projects' indexes,
//! lost with the old machine, are still to be restored. An operator lifts it, so a server that
//! runs with it up says so, more loudly the longer it stays.
//!
//! Every run puts it up before anything else, and none takes it down, however it ends. So a
//! server started by mistake, on the empty store it makes itself or on one that was to be
//! replaced, deletes nothing there; the cost is storage, if the operator goes on with the old one.

use super::super::restore::install::write_durable;
use crate::slow_remote::provider_check::NEW_HOST_HOLD;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{error, warn};

const TEXT: &str = "Written by jkbase-server restore-control. While this file is here, \
    nothing in the slow tier is deleted for being unknown to every index or queued for deletion.\n\
    Remove it once every project's files are restored: see docs/restore-control.md, step 7.\n\
    Then every slow-tier object that no project's index names is deleted. An index in a \
    set-aside-* directory doesn't count: put back first what is still needed from there.\n";
const REMIND_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Up this long, it is more likely forgotten than needed.
const LONG: Duration = Duration::from_secs(7 * 24 * 3600);

pub(super) fn path(objectstore: &Path) -> PathBuf {
    objectstore.join(NEW_HOST_HOLD)
}

/// Put it up, durable. If it was up already, its age goes on.
pub(super) fn raise(objectstore: &Path) -> Result<()> {
    let hold = path(objectstore);
    if std::fs::exists(&hold)? {
        return Ok(());
    }
    write_durable(&hold, TEXT)
}

/// How long the hold has been up; `None`: it isn't. One that can't be looked at is up.
fn up_for(objectstore: &Path) -> Option<Duration> {
    match path(objectstore).symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        m => Some(
            m.and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .unwrap_or_default(),
        ),
    }
}

/// Say that the hold is up, if it is. Returns whether it is.
fn remind(objectstore: &Path) -> bool {
    let Some(up) = up_for(objectstore) else {
        return false;
    };
    let (days, file) = (up.as_secs() / 86_400, path(objectstore));
    let file = file.display();
    if up < LONG {
        warn!(%file, days, "this machine's control store was restored: the slow tier deletes \
            nothing until every project's files are back and this file is removed \
            (docs/restore-control.md)");
    } else {
        error!(%file, days, "the slow tier still deletes nothing, and what it keeps is paid for: \
            is the restore finished? Then remove this file (docs/restore-control.md)");
    }
    true
}

/// While the server runs, say at its start and once a day that the hold is up, until it isn't.
pub(crate) fn watch(data_dir: &Path) {
    let objectstore = data_dir.join("objectstore");
    if !remind(&objectstore) {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(REMIND_EVERY).await;
            if !remind(&objectstore) {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::super::restore::tests::command::Logs;
    use super::*;

    /// What is logged for a hold `age` old, or for none.
    fn said(age: Option<Duration>) -> String {
        let dir = tempfile::tempdir().unwrap();
        if let Some(age) = age {
            raise(dir.path()).unwrap();
            let f = std::fs::File::options().write(true).open(path(dir.path()));
            let then = std::time::SystemTime::now() - age;
            f.unwrap().set_modified(then).unwrap();
            raise(dir.path()).unwrap();
        }
        let logs = Logs::default();
        let to = logs.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || to.clone())
            .finish();
        let log = crate::test_log::capture(sub);
        let up = remind(dir.path());
        drop(log);
        assert_eq!(up, age.is_some());
        String::from_utf8(logs.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn a_hold_is_warned_of_and_an_old_one_is_an_error() {
        let day = Duration::from_secs(86_400);
        assert_eq!(said(None), "");
        for (age, level, days) in [
            (Duration::ZERO, " WARN ", "days=0"),
            (6 * day, " WARN ", "days=6"),
            (8 * day, " ERROR ", "days=8"),
        ] {
            let s = said(Some(age));
            assert!(s.contains(level) && s.contains(days), "{s}");
            assert!(s.contains(NEW_HOST_HOLD), "{s}");
        }
    }
}
