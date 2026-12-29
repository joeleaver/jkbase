//! Server-side copies: how many run at once, and the bytes of one.
//!
//! The bytes are really copied, into segments of the copy's own: the off-host backup
//! (`index/backup.rs`) names a segment by one key's rows alone.
//!
//! A copy costs its sender a few hundred bytes and this host gigabytes of reads and writes, so
//! copies have turns, and share one pace. A client that goes away takes its copy along: the
//! request's future is dropped, and with it the pending segment.

use super::*;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use jkbase_pace::ReadLimit;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use tokio_util::io::StreamReader;

/// Copies one store runs at once. SDKs send ten parts at a time; the rest wait their turn.
pub(super) const COPIES_PER_STORE: usize = 4;

/// Copies the whole server runs at once: enough that a few projects at their limit leave turns.
static TURNS: Semaphore = Semaphore::const_new(32);

/// How long a copy waits for its turn before it is refused. Within the minute many clients give
/// a request, so that they hear of it and come back later.
const WAIT: Duration = Duration::from_secs(20);

/// How fast all copies together read: tenants' VMs are on the same disks. The largest copy alone
/// takes 40 seconds of it.
static PACE: LazyLock<ReadLimit> = LazyLock::new(|| ReadLimit::bytes_per_sec(128 << 20));

/// Held in memory at a time, per copy. A read of a client's size would be a thread hop per 4 KiB.
const CHUNK: usize = 256 * 1024;

/// A copy's turn, until dropped.
pub(crate) struct CopyTurn {
    _here: OwnedSemaphorePermit,
    _server: SemaphorePermit<'static>,
}

impl ObjectStore {
    pub(crate) async fn copy_turn(&self) -> Result<CopyTurn> {
        let permits = self.inner.copy_permits.clone();
        let turn = async {
            // This store's first: who waits for it keeps no other project waiting.
            let here = permits.acquire_owned().await.ok()?;
            let server = TURNS.acquire().await.ok()?;
            Some(CopyTurn {
                _here: here,
                _server: server,
            })
        };
        let turn = tokio::time::timeout(WAIT, turn).await;
        turn.ok().flatten().ok_or_else(|| {
            ObjectError::SlowDown("too many copies are running; try again later".into())
        })
    }
}

/// Bytes `[start, start + len)` of `body` for the write loop. Fails rather than end
/// early: a short copy would be stored, and its client delete the source.
pub(crate) fn copied(body: ObjectBody, start: u64, len: u64) -> impl AsyncRead + Send + Unpin {
    let read = Arc::new(AtomicU64::new(0));
    let done = read.clone();
    let bytes = body.stream_in(start, len, CHUNK).and_then(move |chunk| {
        let done = done.clone();
        async move {
            PACE.take(chunk.len() as u64).await;
            done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            Ok(chunk)
        }
    });
    let whole = futures_util::stream::once(async move {
        match read.load(Ordering::Relaxed) {
            n if n == len => Ok(Bytes::new()),
            n => Err(std::io::Error::other(format!(
                "a copy's source ended after {n} of {len} bytes"
            ))),
        }
    });
    StreamReader::new(Box::pin(bytes.chain(whole)))
}
