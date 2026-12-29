//! The host's own small synced write in its data directory: whether storage answers at all. No guest
//! answers for it, so it is what a verdict about a guest waits for. One at a time for all VMs, and only
//! while one is in doubt.

use super::judge::OwnDisk;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::time::Instant;
use tracing::warn;

/// One name for good: what a server that died left is written over, or removed by the next.
const FILE: &str = ".jkbase-host-disk-check";

type Work = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

#[derive(Clone)]
pub(super) struct HostDisk {
    file: PathBuf,
    write: Arc<Work>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// When the write that goes on began.
    open: Option<Instant>,
    /// When the last one that ended began, and whether it worked.
    done: Option<(Instant, bool)>,
}

impl HostDisk {
    pub(super) fn new(data_dir: &Path) -> Self {
        Self::with(data_dir, write_and_remove)
    }

    pub(super) fn with(
        data_dir: &Path,
        write: impl Fn(&Path) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            file: data_dir.join(FILE),
            write: Arc::new(write),
            state: Default::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn dir(&self) -> &Path {
        self.file.parent().unwrap()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove what an earlier server left. Waits for nobody.
    pub(super) fn clean_up(&self) {
        let file = self.file.clone();
        let _ = std::thread::Builder::new().spawn(move || std::fs::remove_file(file));
    }

    /// What a write says that began at `since` or later. Begins one if there is none. One that began
    /// before and still goes on says it as well.
    pub(super) fn ask(&self, since: Instant) -> OwnDisk {
        let now = Instant::now();
        let mut s = self.state();
        if let Some(open) = s.open {
            return OwnDisk::Waits(now.duration_since(open));
        }
        match s.done {
            Some((began, true)) if began >= since => return OwnDisk::Answers,
            Some((began, false)) if began >= since => return OwnDisk::Fails,
            _ => {}
        }
        let me = self.clone();
        let begun = std::thread::Builder::new()
            .name("host-disk-check".into())
            .spawn(move || me.work(now));
        if begun.is_err() {
            return OwnDisk::Fails;
        }
        s.open = Some(now);
        OwnDisk::Waits(now.duration_since(now))
    }

    /// Whether a write goes on, and how long it has.
    pub(super) fn waits(&self) -> Option<std::time::Duration> {
        self.state().open.map(|o| o.elapsed())
    }

    fn work(&self, began: Instant) {
        let write = std::panic::AssertUnwindSafe(|| (self.write)(&self.file));
        let done = std::panic::catch_unwind(write);
        let worked = match done {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                warn!(error = %e, "the host's own check of its disk failed");
                false
            }
            Err(_) => false,
        };
        let mut s = self.state();
        s.open = None;
        s.done = Some((began, worked));
    }
}

/// A new file each time, so that the filesystem's journal has to answer too.
fn write_and_remove(file: &Path) -> std::io::Result<()> {
    let written = std::fs::File::create(file).and_then(|mut f| {
        f.write_all(&[b'j'; 4096])?;
        f.sync_all()
    });
    let removed = std::fs::remove_file(file);
    written.and(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    async fn ended(d: &HostDisk, since: Instant) -> OwnDisk {
        for _ in 0..2000 {
            match d.ask(since) {
                OwnDisk::Waits(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                done => return done,
            }
        }
        panic!("it hangs")
    }

    #[tokio::test]
    async fn it_writes_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let left = || std::fs::read_dir(dir.path()).unwrap().count();
        let d = HostDisk::new(dir.path());
        assert_eq!(d.waits(), None);
        assert_eq!(ended(&d, Instant::now()).await, OwnDisk::Answers);
        assert_eq!(left(), 0);
        // What a server left that died in it.
        std::fs::write(dir.path().join(FILE), "").unwrap();
        d.clean_up();
        for _ in 0..2000 {
            if left() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(left(), 0);
        // No such directory: an answer, though not a good one.
        let d = HostDisk::new(&dir.path().join("gone"));
        assert_eq!(ended(&d, Instant::now()).await, OwnDisk::Fails);
    }

    #[test]
    fn a_write_that_fails_half_way_is_removed_too() {
        let dir = tempfile::tempdir().unwrap();
        // A file that takes no write: the removal is all that works.
        let file = dir.path().join(FILE);
        std::os::unix::fs::symlink("/dev/full", &file).unwrap();
        assert!(write_and_remove(&file).is_err());
        assert!(file.symlink_metadata().is_err(), "left behind");
    }

    #[tokio::test]
    async fn one_at_a_time_and_a_new_one_for_a_later_doubt() {
        let writes = Arc::new(AtomicUsize::new(0));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (n, wait) = (writes.clone(), Mutex::new(wait));
        let d = HostDisk::with(Path::new("/nonexistent"), move |_| {
            n.fetch_add(1, SeqCst);
            wait.lock().unwrap().recv().unwrap();
            Ok(())
        });
        let first = Instant::now();
        d.ask(first);
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Whoever comes later hears of the same one, and how long it hangs.
        let OwnDisk::Waits(w) = d.ask(Instant::now()) else {
            panic!("done?")
        };
        assert!(w >= Duration::from_millis(30));
        assert!(d.waits().unwrap() >= w);
        go.send(()).unwrap();
        assert_eq!(ended(&d, first).await, OwnDisk::Answers);
        assert_eq!(writes.load(SeqCst), 1);
        // It says nothing about what came after it began.
        go.send(()).unwrap();
        assert_eq!(ended(&d, Instant::now()).await, OwnDisk::Answers);
        assert_eq!(writes.load(SeqCst), 2);
    }

    #[tokio::test]
    async fn a_panic_doesnt_pass_for_a_hang() {
        let d = HostDisk::with(Path::new("/nonexistent"), |_| panic!("the test's"));
        assert_eq!(ended(&d, Instant::now()).await, OwnDisk::Fails);
    }
}
