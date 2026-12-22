//! Ctrl-C and its like. Staging holds the opened control store, every secret of the platform, so
//! a run that is stopped takes it along. Once files outside staging are being put in place, which
//! takes moments, a first signal waits for that to end.

use super::super::restore::install::remove_tree;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::signal::unix::{Signal, SignalKind, signal};

#[derive(Debug, Default)]
enum At {
    /// Nothing to clean up.
    #[default]
    Idle,
    Staging(PathBuf),
    /// Putting things in place.
    Placing,
}

#[derive(Debug, Default)]
pub(crate) struct Interrupt(Mutex<At>);

impl Interrupt {
    fn set(&self, at: At) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    pub(super) fn staging(&self, dir: &Path) {
        self.set(At::Staging(dir.into()));
    }

    pub(super) fn placing(&self) {
        self.set(At::Placing);
    }

    pub(super) fn idle(&self) {
        self.set(At::Idle);
    }

    /// A signal came: clean up, `then` end the process, which must not return to a run that has
    /// lost its staging. `None`: not now. `then` is called with the lock held, so the run can't
    /// begin placing things meanwhile.
    pub(super) fn hit<T>(&self, then: impl FnOnce() -> T) -> Option<T> {
        let at = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match &*at {
            At::Placing => return None,
            At::Idle => {}
            At::Staging(dir) => {
                // Again if the run made a file meanwhile.
                let gone = (0..5).any(|_| remove_tree(dir).is_ok());
                if !gone {
                    eprintln!("\n{} is left: it holds secrets. Delete it.", dir.display());
                }
            }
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
            let end = || std::process::exit(code);
            if again {
                end();
            }
            at.hit(end);
            again = true;
            eprintln!("\nPutting things in place: wait a moment. Once more stops it halfway.");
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
        if let Some(dir) = std::env::var_os(DIR) {
            let at = Arc::new(Interrupt::default());
            at.staging(Path::new(&dir));
            watch(at).unwrap();
            let me = std::process::id().to_string();
            Command::new("kill").args(["-INT", &me]).status().unwrap();
            // As the question does.
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(staging.join("deeper")).unwrap();
        std::fs::write(staging.join("deeper/secret"), b"s").unwrap();
        let name = "offsite::restore_control::interrupt::tests::\
                    a_real_signal_removes_staging_and_ends_the_process";
        let ran = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(DIR, &staging)
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(130), "{ran:?}");
        assert!(!staging.exists());
    }
}
