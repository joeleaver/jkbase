//! Reading the index file into the page cache ahead of a snapshot
//! ([`ObjectStore::warm_index`]). A snapshot walks the index in key order, which on a disk is
//! one random page after another; the file from start to end is one long read.

use super::*;
use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Bytes read at a time: big enough to read a disk at its full speed, small enough that a read
/// given up ends soon.
const CHUNK: usize = 1 << 20;

/// Tells the reading thread to stop once nobody waits for it.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

impl ObjectStore {
    /// Read the index file once from start to end, so that a snapshot right after finds it in
    /// the page cache. Returns the bytes read, or `None`, with nothing read, if it is larger
    /// than `max_bytes`. Dropping the future ends the read within a [`CHUNK`].
    ///
    /// It takes no lock and no transaction, only a second handle on the file: what a write
    /// changes meanwhile is in the cache by that write. Nothing read is looked at. Plain reads,
    /// not `posix_fadvise(WILLNEED)` or `readahead`: those can't be stopped, nor say when they are
    /// done, so the walk would compete with them.
    pub async fn warm_index(&self, max_bytes: u64) -> Result<Option<u64>> {
        // The path alone: a read given up doesn't keep the store open.
        let path = self.inner.index_path.clone();
        #[cfg(feature = "test-support")]
        let hold = self.inner.warm_hold.lock().unwrap().take();
        #[cfg(feature = "test-support")]
        if let Some(h) = &hold {
            h.begun.notify_one();
        }
        read_through(move || {
            #[cfg(feature = "test-support")]
            if let Some(h) = hold {
                let _ = h.until_dropped.recv();
            }
            let file = File::open(path)?;
            let len = file.metadata()?.len();
            // No further than it was: it may grow meanwhile.
            Ok((len <= max_bytes).then(|| file.take(len)))
        })
        .await
    }
}

/// Holds a read before its first byte ([`ObjectStore::hold_next_warm`]).
#[cfg(feature = "test-support")]
pub(super) struct WarmHold {
    begun: Arc<tokio::sync::Notify>,
    until_dropped: std::sync::mpsc::Receiver<()>,
}

#[cfg(feature = "test-support")]
impl ObjectStore {
    /// The next [`Self::warm_index`] says it has begun by the `Notify`, before it first waits,
    /// and reads nothing until the sender is dropped.
    pub fn hold_next_warm(&self) -> (Arc<tokio::sync::Notify>, std::sync::mpsc::Sender<()>) {
        let begun = Arc::new(tokio::sync::Notify::new());
        let (held, until_dropped) = std::sync::mpsc::channel();
        *self.inner.warm_hold.lock().unwrap() = Some(WarmHold {
            begun: begun.clone(),
            until_dropped,
        });
        (begun, held)
    }
}

async fn read_through<R: Read>(
    open: impl FnOnce() -> io::Result<Option<R>> + Send + 'static,
) -> Result<Option<u64>> {
    let stop = StopOnDrop(Arc::default());
    let stopped = stop.0.clone();
    let read = tokio::task::spawn_blocking(move || {
        let Some(mut from) = open()? else {
            return Ok(None);
        };
        let (mut buf, mut total) = (vec![0; CHUNK], 0);
        while !stopped.load(Relaxed) {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total += n as u64,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(total))
    });
    Ok(read.await.map_err(io::Error::other)??)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The whole file or, over the limit, none of it; a file that can't be read is an error.
    #[tokio::test]
    async fn the_whole_index_is_read_or_none_of_it() {
        let dir = std::env::temp_dir().join(format!("jkb-obj-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = ObjectStore::open(&dir).unwrap();
        let len = std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len();
        assert!(len > 0);
        for _again in 0..2 {
            assert_eq!(s.warm_index(len).await.unwrap(), Some(len));
        }
        assert_eq!(s.warm_index(len - 1).await.unwrap(), None);
        std::fs::remove_file(dir.join(INDEX_FILE)).unwrap();
        assert!(s.warm_index(len).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Never ends, and says so when it is dropped.
    struct Endless(mpsc::Sender<()>);

    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(1));
            Ok(buf.len())
        }
    }

    impl Drop for Endless {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn a_read_nobody_waits_for_ends() {
        let (tx, ended) = mpsc::channel();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let read = async {
            let read = read_through(move || Ok(Some(Endless(tx))));
            tokio::time::timeout(Duration::from_millis(50), read).await
        };
        assert!(rt.block_on(read).is_err(), "given up");
        let ended = ended.recv_timeout(Duration::from_secs(30));
        rt.shutdown_background(); // which would wait for ever for a read that goes on
        ended.expect("the read ended");
    }
}
