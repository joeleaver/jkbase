//! Ctrl-C and its like. Staging holds the opened control store, every secret of the platform, so
//! a run that is stopped takes it along. Once files outside staging are being put in place, which
//! takes moments, a first signal waits for that to end.

use super::super::restore::install::remove_tree;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::signal::unix::{Signal, SignalKind, signal};

#[derive(Debug, Default)]
enum At {
    /// Nothing to clean up.
    #[default]
    Idle,
    /// To take along; it need not exist.
    Staging(PathBuf),
    /// Putting things in place.
    Placing,
}

/// What to clean up, and what is true of the machine if the run ends now.
#[derive(Debug, Default)]
pub(crate) struct Interrupt(Mutex<(At, String)>);

/// Said when a second signal ends a run while it puts things in place.
const HALFWAY: &str = "Stopped halfway, as by a crash. Don't start the server.\n\
    Next: run this again; if it says that a control store is there, with --replace. If you don't, \
    delete control-restore in the data directory: it holds every secret of the platform.\n\
    See docs/restore-control.md, \"If it stops halfway\".";

impl Interrupt {
    fn set(&self, at: At, ending: String) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = (at, ending);
    }

    pub(super) fn staging(&self, dir: &Path, ending: String) {
        self.set(At::Staging(dir.into()), ending);
    }

    pub(super) fn placing(&self) {
        self.set(At::Placing, String::new());
    }

    pub(super) fn idle(&self, ending: String) {
        self.set(At::Idle, ending);
    }

    /// A signal came: clean up, say on `err` how things stand, `then` end the process, which must
    /// not return to a run that has lost its staging. `None`: not now. `then` is called with the
    /// lock held, so the run can't begin placing things meanwhile.
    pub(super) fn hit<T>(&self, err: &mut dyn Write, then: impl FnOnce() -> T) -> Option<T> {
        let at = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (at, ending) = &*at;
        match at {
            At::Placing => return None,
            At::Idle => {}
            At::Staging(dir) => {
                // Again if the run made a file meanwhile.
                let gone = (0..5).any(|_| remove_tree(dir).is_ok());
                if !gone {
                    let _ = writeln!(
                        err,
                        "{} is left: it holds secrets. Delete it.",
                        dir.display()
                    );
                }
            }
        }
        // Not `eprintln`: after a hangup nobody may be there to read it, and it would panic.
        if !ending.is_empty() {
            let _ = writeln!(err, "\nStopped.\n{ending}");
        }
        Some(then())
    }
}

/// End the process with `at` cleaned up when told to stop. Needs a runtime with more than one
/// thread: the question is asked on the caller's.
pub(super) fn watch(at: Arc<Interrupt>) -> std::io::Result<()> {
    let mut of = [
        (signal(SignalKind::interrupt())?, 130),
        (signal(SignalKind::terminate())?, 143),
        (signal(SignalKind::hangup())?, 129),
    ];
    tokio::spawn(async move {
        let mut again = false;
        loop {
            let code = next(&mut of).await;
            let mut err = std::io::stderr();
            if again {
                let _ = writeln!(err, "\n{HALFWAY}");
                std::process::exit(code);
            }
            at.hit(&mut err, || std::process::exit(code));
            again = true;
            let _ = writeln!(
                err,
                "\nPutting things in place: wait a moment. Once more stops it halfway."
            );
        }
    });
    Ok(())
}

async fn next(of: &mut [(Signal, i32); 3]) -> i32 {
    let [(a, ac), (b, bc), (c, cc)] = of;
    tokio::select! {
        _ = a.recv() => *ac,
        _ = b.recv() => *bc,
        _ = c.recv() => *cc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const DIR: &str = "JKBASE_TEST_INTERRUPT_DIR";

    /// Ends its process, so it runs in one of its own: this test again, told so by [`DIR`].
    #[tokio::test(flavor = "multi_thread")]
    async fn a_real_signal_removes_staging_and_ends_the_process() {
        let name = "a_real_signal_removes_staging_and_ends_the_process";
        let Some(dir) = std::env::var_os(DIR) else {
            let (err, staging_left) = signalled(name);
            assert!(!staging_left);
            assert_eq!(err, "\nStopped.\nhow things stand\n");
            return;
        };
        let at = Arc::new(Interrupt::default());
        at.staging(Path::new(&dir), "how things stand".into());
        watch(at).unwrap();
        interrupt_me();
        // As the question does.
        std::thread::sleep(LONG);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn while_things_are_put_in_place_only_a_second_signal_ends_the_process() {
        let name = "while_things_are_put_in_place_only_a_second_signal_ends_the_process";
        if std::env::var_os(DIR).is_none() {
            let (err, staging_left) = signalled(name);
            assert!(staging_left);
            let (first, second) = err.split_once("Stopped halfway").unwrap();
            assert!(first.contains("still going\n"), "{err}");
            assert!(second.contains("Don't start the server"), "{err}");
            assert!(second.contains("delete control-restore"), "{err}");
            return;
        }
        let at = Arc::new(Interrupt::default());
        at.placing();
        watch(at).unwrap();
        interrupt_me();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = writeln!(std::io::stderr(), "still going");
        interrupt_me();
        std::thread::sleep(LONG);
    }

    const LONG: std::time::Duration = std::time::Duration::from_secs(30);

    fn interrupt_me() {
        let me = std::process::id().to_string();
        Command::new("kill").args(["-INT", &me]).status().unwrap();
    }

    /// Run the test `name` in a process of its own that a signal ends: what it printed to standard
    /// error, and whether staging was left.
    fn signalled(name: &str) -> (String, bool) {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(staging.join("deeper")).unwrap();
        std::fs::write(staging.join("deeper/secret"), b"s").unwrap();
        let name = format!("offsite::restore_control::interrupt::tests::{name}");
        let ran = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(DIR, &staging)
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(130), "{ran:?}");
        (String::from_utf8(ran.stderr).unwrap(), staging.exists())
    }
}
