//! Ctrl-C and its like. Staging holds what a copy opened to, the control store with every secret of
//! the platform or a tenant's database, so a run that is stopped takes it along. Once files outside
//! staging are being put in place, which takes moments, a first signal waits for that to end.

use super::install::remove_tree;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::signal::unix::{Signal, SignalKind, signal};

#[derive(Debug, Default)]
enum At {
    /// Nothing to clean up.
    #[default]
    Idle,
    /// To take along; it need not exist.
    Staging(PathBuf),
    /// Putting things in place. What to say if a second signal ends the run in the midst of it.
    Placing(&'static str),
}

#[derive(Debug, Default)]
struct State {
    at: At,
    /// How things stand if the run ends now.
    ending: String,
    /// What earlier work of this run leaves to do, however it ends.
    also: String,
    /// A signal came while things were put in place.
    asked: bool,
}

/// What to clean up, and what is true of the machine if the run ends now.
#[derive(Debug, Default)]
pub(crate) struct Interrupt(Mutex<State>);

impl Interrupt {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, at: At, ending: String) {
        let mut s = self.state();
        (s.at, s.ending) = (at, ending);
    }

    pub(in crate::offsite) fn staging(&self, dir: &Path, ending: String) {
        self.set(At::Staging(dir.into()), ending);
    }

    /// Do `change`, after which `ending` is how things stand and `dir` is to be taken along. No
    /// signal falls between the two, to say what was true before.
    pub(in crate::offsite) fn staging_after<T>(
        &self,
        dir: &Path,
        change: impl FnOnce() -> T,
        ending: impl FnOnce() -> String,
    ) -> T {
        let mut s = self.state();
        let done = change();
        (s.at, s.ending) = (At::Staging(dir.into()), ending());
        done
    }

    pub(in crate::offsite) fn placing(&self, halfway: &'static str) {
        self.set(At::Placing(halfway), String::new());
    }

    pub(in crate::offsite) fn idle(&self, ending: String) {
        self.set(At::Idle, ending);
    }

    /// Say `also` too, if a signal ends the run from now on.
    pub(in crate::offsite) fn also(&self, also: String) {
        self.state().also = also;
    }

    /// Whether a signal was put off while things were put in place: stop before anything else.
    pub(in crate::offsite) fn asked(&self) -> bool {
        self.state().asked
    }

    /// A signal came: clean up, say on `err` how things stand, `then` end the process, which must
    /// not return to a run that has lost its staging. `None`: not now, as things are being put in
    /// place and none came before. `then` is called with the lock held, so the run can't begin
    /// or end placing things meanwhile.
    pub(in crate::offsite) fn hit<T>(
        &self,
        err: &mut dyn Write,
        then: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut s = self.state();
        match &s.at {
            At::Placing(halfway) if s.asked => {
                let _ = writeln!(err, "\n{halfway}");
                let _ = err.write_all(s.also.as_bytes());
                return Some(then());
            }
            At::Placing(_) => {
                s.asked = true;
                let _ = writeln!(
                    err,
                    "\nPutting things in place: wait a moment. Once more stops it halfway."
                );
                return None;
            }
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
        if !s.ending.is_empty() {
            let _ = writeln!(err, "\nStopped.\n{}", s.ending);
        }
        let _ = err.write_all(s.also.as_bytes());
        Some(then())
    }
}

/// End the process with `at` cleaned up when told to stop. Needs a runtime with more than one
/// thread: the question is asked on the caller's.
pub(in crate::offsite) fn watch(at: Arc<Interrupt>) -> std::io::Result<()> {
    let mut of = [
        (signal(SignalKind::interrupt())?, 130),
        (signal(SignalKind::terminate())?, 143),
        (signal(SignalKind::hangup())?, 129),
    ];
    tokio::spawn(async move {
        loop {
            let code = next(&mut of).await;
            at.hit(&mut std::io::stderr(), || std::process::exit(code));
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
            assert_eq!(second, ", and what to do\n");
            return;
        }
        let at = Arc::new(Interrupt::default());
        at.placing("Stopped halfway, and what to do");
        watch(at).unwrap();
        interrupt_me();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = writeln!(std::io::stderr(), "still going");
        interrupt_me();
        std::thread::sleep(LONG);
    }

    /// A signal put off, then another once things are in place: the run isn't halfway any more.
    #[test]
    fn a_second_signal_after_the_placing_says_how_things_stand() {
        let at = Interrupt::default();
        let hit = |at: &Interrupt| {
            let mut said = Vec::new();
            let ended = at.hit(&mut said, || ()).is_some();
            (ended, String::from_utf8(said).unwrap())
        };
        at.placing("halfway");
        assert!(!at.asked());
        let (ended, said) = hit(&at);
        assert!(!ended && said.contains("wait a moment"), "{said}");
        assert!(at.asked());
        at.idle("all is in place".into());
        assert_eq!(hit(&at), (true, "\nStopped.\nall is in place\n".into()));
        at.placing("halfway");
        assert_eq!(hit(&at), (true, "\nhalfway\n".into()));
    }

    /// Whenever a signal falls, what it says is true: `there` is the change.
    #[test]
    fn no_signal_falls_between_a_change_and_what_is_said_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let there = &dir.path().join("there");
        let at = &Interrupt::default();
        at.idle("not there".into());
        let changing = &std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                changing.wait();
                let mut said = Vec::new();
                at.hit(&mut said, || assert!(there.exists())).unwrap();
                assert_eq!(said, b"\nStopped.\nthere\n");
            });
            let change = || {
                std::fs::write(there, b"").unwrap();
                changing.wait();
                // Long enough for the signal to be waiting.
                std::thread::sleep(std::time::Duration::from_millis(200));
            };
            at.staging_after(&dir.path().join("staging"), change, || "there".into());
        });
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
        let name = format!("offsite::restore::interrupt::tests::{name}");
        let ran = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(DIR, &staging)
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(130), "{ran:?}");
        (String::from_utf8(ran.stderr).unwrap(), staging.exists())
    }
}
