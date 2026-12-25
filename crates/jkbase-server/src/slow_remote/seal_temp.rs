//! Seal a local segment into a temp file for upload. The engine hands the segment over as a
//! pinned byte stream (`ObjectStore::move_source`), so an overwrite can't delete it mid-copy.
//! It is read and sealed at idle disk priority ([`on_idle_thread`]).
//!
//! The temp file is created new (`O_EXCL`) with mode 0600, under a name no other call uses, and
//! removed however the move ends ([`SealedTemp`]'s drop). One left by a crash is swept when the
//! work dir is next prepared (`config::prepare_work_dir`).
//!
//! **Cancellation.** A blocking task can't be aborted, so a seal whose caller goes away (a move
//! timed out, a delete stopped the mover) tells the task through a shared [`Hand`]: the task's
//! next read of the source fails, it stops writing, and the task itself removes the file. Only
//! whoever finishes last removes it: the caller if the task completed before the caller went,
//! the task otherwise. So the file never outlives the seal, and is never unlinked while the
//! task still writes it. A panic in the task (the sealer, or a source that panics) unwinds
//! through [`TaskSide`], which removes the file: the caller only sees the task fail.

use super::config::TEMP_PREFIX;
use super::idle_io::on_idle_thread;
use anyhow::{Context, Result, bail};
use jkbase_objectstore::segments::ByteStream;
use jkbase_seal::{Encoding, ObjectId, ObjectKey, SealedInfo};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_util::io::{StreamReader, SyncIoBridge};

/// A sealed copy on disk, removed when dropped.
pub(crate) struct SealedTemp {
    path: PathBuf,
    pub(crate) info: SealedInfo,
}

impl SealedTemp {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SealedTemp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Who owns the temp file between the caller and its blocking task.
#[derive(Default)]
struct HandState {
    /// The caller went away: the task must stop and clean up.
    cancelled: bool,
    /// The task finished with a complete file: the caller (or its drop) owns it now.
    done: bool,
}

#[derive(Clone, Default)]
struct Hand(Arc<Mutex<HandState>>);

impl Hand {
    fn cancelled(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).cancelled
    }
}

/// The caller's side: dropped before the caller takes the file, it cancels the task, and
/// removes the file if the task had already finished it.
struct CallerSide {
    hand: Hand,
    path: Option<PathBuf>,
}

impl Drop for CallerSide {
    fn drop(&mut self) {
        let Some(p) = self.path.take() else { return };
        let mut st = self.hand.0.lock().unwrap_or_else(|p| p.into_inner());
        st.cancelled = true;
        if st.done {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The blocking task's side: unless the task hands a complete file over (`done`), dropping
/// it removes the file. Dropped on every way out of the task, a panic's unwind included.
struct TaskSide {
    hand: Hand,
    path: PathBuf,
}

impl Drop for TaskSide {
    fn drop(&mut self) {
        let st = self.hand.0.lock().unwrap_or_else(|p| p.into_inner());
        if !st.done {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A source read that fails once the caller has gone, so the seal stops at its next read.
struct StopOnCancel<R> {
    inner: R,
    hand: Hand,
}

impl<R: Read> Read for StopOnCancel<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.hand.cancelled() {
            return Err(std::io::Error::other("seal cancelled"));
        }
        self.inner.read(buf)
    }
}

/// Seal everything `src` yields (exactly `expect` plaintext bytes) under `(key, id)` into a new
/// temp file in `work_dir`. A source shorter or longer than `expect` is an error: the segment
/// changed or was reclaimed, and the copy would not match the size the index records.
pub(crate) async fn seal_stream(
    src: ByteStream,
    key: ObjectKey,
    id: ObjectId,
    expect: u64,
    work_dir: &Path,
) -> Result<SealedTemp> {
    let path = work_dir.join(format!("{TEMP_PREFIX}{}", id.to_hex()));
    let hand = Hand::default();
    let mut caller = CallerSide {
        hand: hand.clone(),
        path: Some(path.clone()),
    };
    let p = path.clone();
    let info = on_idle_thread(move || -> Result<SealedInfo> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
            .with_context(|| format!("creating {}", p.display()))?;
        // From here the file is ours to remove until it is handed over.
        let task = TaskSide {
            hand: hand.clone(),
            path: p.clone(),
        };
        let sealed = (|| -> Result<SealedInfo> {
            let reader = StopOnCancel {
                inner: SyncIoBridge::new(StreamReader::new(src)),
                hand: hand.clone(),
            };
            let mut w = BufWriter::with_capacity(1 << 20, file);
            let info = jkbase_seal::seal(&key, &id, Encoding::None, reader, &mut w)?;
            w.flush()?;
            Ok(info)
        })();
        let result = {
            let mut st = hand.0.lock().unwrap_or_else(|p| p.into_inner());
            match sealed {
                Ok(info) if !st.cancelled => {
                    st.done = true;
                    Ok(info)
                }
                // Failed, or the caller is gone: `task` removes it, nobody else will.
                other => other.and_then(|_| bail!("seal cancelled")),
            }
        };
        drop(task);
        result
    })
    .await
    .context("seal task")??;
    if info.plain_len != expect {
        // `caller`'s drop removes the finished file.
        bail!(
            "segment yielded {} bytes, the index records {expect}",
            info.plain_len
        );
    }
    caller.path = None;
    Ok(SealedTemp { path, info })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A panic inside the seal task (here: its source panics) leaves no temp file behind, and
    /// the caller gets an error rather than the panic.
    #[tokio::test]
    async fn a_panicking_seal_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let src: ByteStream = Box::pin(futures_util::stream::unfold(0u8, |n| async move {
            if n == 2 {
                panic!("source blew up");
            }
            Some((Ok::<_, std::io::Error>(Bytes::from(vec![n; 70_000])), n + 1))
        }));
        let id = ObjectId::random();
        let key = jkbase_seal::DataKey::generate().object_key(&id);
        let err = seal_stream(src, key, id, u64::MAX, dir.path())
            .await
            .err()
            .expect("the panic is an error");
        assert!(format!("{err:#}").contains("seal task"), "{err:#}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The source is read in the idle class, and no pool thread its reads had spawned stays in it to
    /// serve tenants.
    #[tokio::test]
    async fn a_seal_reads_idle_and_leaves_the_servers_pool_alone() {
        use jkbase_pace::priority::io_is_idle;
        use tokio::task::spawn_blocking;
        let dir = tempfile::tempdir().unwrap();
        let idle = Arc::new(Mutex::new(Vec::new()));
        let seen = idle.clone();
        let src: ByteStream = Box::pin(futures_util::stream::unfold(0u8, move |n| {
            let seen = seen.clone();
            async move {
                // As `tokio::fs` reads.
                let read = spawn_blocking(io_is_idle).await.unwrap();
                seen.lock().unwrap().push(read);
                (n < 3).then(|| (Ok::<_, std::io::Error>(Bytes::from_static(b"abcd")), n + 1))
            }
        }));
        let id = ObjectId::random();
        let key = jkbase_seal::DataKey::generate().object_key(&id);
        seal_stream(src, key, id, 12, dir.path()).await.unwrap();
        assert_eq!(*idle.lock().unwrap(), [true; 4]);
        // Two at once, so more than the last thread used is asked.
        let both = Arc::new(std::sync::Barrier::new(2));
        let ask = |b: Arc<std::sync::Barrier>| {
            spawn_blocking(move || {
                b.wait();
                io_is_idle()
            })
        };
        let (a, b) = tokio::join!(ask(both.clone()), ask(both));
        assert_eq!((a.unwrap(), b.unwrap()), (false, false));
    }

    /// A seal cut off mid-stream (its caller timed out) stops reading its source, and its
    /// temp file is gone once the task ends, removed by the task rather than unlinked under it.
    #[tokio::test]
    async fn a_cancelled_seal_stops_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let polled = Arc::new(AtomicUsize::new(0));
        let p = polled.clone();
        let src: ByteStream = Box::pin(futures_util::stream::unfold((), move |()| {
            let p = p.clone();
            async move {
                p.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                Some((Ok::<_, std::io::Error>(Bytes::from(vec![7u8; 4096])), ()))
            }
        }));
        let id = ObjectId::random();
        let key = jkbase_seal::DataKey::generate().object_key(&id);
        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            seal_stream(src, key, id, u64::MAX, dir.path()),
        )
        .await;
        assert!(cut.is_err(), "the endless seal was cut off");
        // The task notices at its next read and cleans up after itself.
        let mut stopped_at = 0;
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let now = polled.load(Ordering::SeqCst);
            if now == stopped_at && std::fs::read_dir(dir.path()).unwrap().count() == 0 {
                break;
            }
            stopped_at = now;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            polled.load(Ordering::SeqCst),
            stopped_at,
            "the source is no longer read"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
