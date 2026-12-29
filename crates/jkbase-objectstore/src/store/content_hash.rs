//! The SHA-256 of an object that was stored without one: completed from parts, or older than the
//! field. Its bytes are read back and the hash recorded, for the version they were read from only.
//!
//! Nothing is pinned meanwhile: a replaced object's bytes go when they would have, and the read
//! fails or its hash is thrown away.

use super::*;
use futures_util::TryStreamExt;
use jkbase_pace::ReadLimit;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use tokio::sync::Semaphore;

/// Objects hashed in the background at once, all projects together. In turn: a tenant with many
/// only makes the others' wait, and whoever can't wait asks for it ([`ObjectStore::object_sha256`]).
static TURNS: Semaphore = Semaphore::const_new(2);

/// How fast those read, together. Nobody waits for them, and they read the disk tenants' VMs are on.
static PACE: LazyLock<ReadLimit> = LazyLock::new(|| ReadLimit::bytes_per_sec(64 << 20));

/// Looks at an object that is replaced each time before it is hashed.
const TRIES: usize = 4;

impl ObjectStore {
    /// The SHA-256 of `bucket/key`'s content now, lowercase hex: as recorded, or worked out from
    /// all its bytes and recorded. The caller compares sizes first, and accounts for the read if
    /// the object is on the slow tier.
    ///
    /// Reads the whole object at full speed, each time it is asked while nothing is recorded: for
    /// the host's own jobs, one at a time per project, never for a request of a tenant's.
    pub async fn object_sha256(&self, bucket: &str, key: &str) -> Result<String> {
        self.sha256_of(bucket, key, &ReadLimit::none(), true).await
    }

    /// Record the SHA-256 of an object just completed from parts, in the background. Best effort:
    /// after a restart, or if the store closes first, [`object_sha256`](Self::object_sha256) does
    /// it when it is asked for.
    pub fn hash_later(&self, bucket: &str, key: &str) {
        // Waiting its turn, it keeps no store open.
        let store = Arc::downgrade(&self.inner);
        let (bucket, key) = (bucket.to_string(), key.to_string());
        tokio::spawn(async move {
            let Ok(_turn) = TURNS.acquire().await else {
                return;
            };
            let Some(inner) = store.upgrade() else {
                return;
            };
            let store = ObjectStore { inner };
            match store.sha256_of(&bucket, &key, &PACE, false).await {
                // Gone meanwhile, or moved to the slow tier: not worth a word, nor a paid read.
                Ok(_)
                | Err(
                    ObjectError::NoSuchBucket(_)
                    | ObjectError::NoSuchKey(_)
                    | ObjectError::SlowTierUnavailable,
                ) => {}
                Err(e) => tracing::warn!(error = %e, "an object's SHA-256 was not recorded"),
            }
            let_go(store.inner);
        });
    }

    async fn sha256_of(
        &self,
        bucket: &str,
        key: &str,
        pace: &ReadLimit,
        slow_too: bool,
    ) -> Result<String> {
        self.check_names(bucket, Some(key), None).await?;
        let mut failed = None;
        for _ in 0..TRIES {
            let (b, k) = (bucket.to_string(), key.to_string());
            let ObjectRow { meta, segments } =
                self.inner.ix(move |ix| ix.get_object(&b, &k)).await?;
            if let Some(sha256) = meta.sha256 {
                return Ok(sha256);
            }
            // The same bytes failed to read a moment ago: it wasn't that they were replaced.
            if let Some((of, e)) = failed.take()
                && of == segments
            {
                return Err(e);
            }
            let sha256 = match self.hash_segments(&segments, pace, slow_too).await {
                Ok(sha256) => sha256,
                Err(e) => {
                    failed = Some((segments, e));
                    continue;
                }
            };
            let (b, k, hash) = (bucket.to_string(), key.to_string(), sha256.clone());
            let record = move |ix: &Index| ix.record_sha256(&b, &k, &segments, &hash);
            if self.inner.ixw(record).await? {
                return Ok(sha256);
            }
        }
        Err(failed.map_or_else(
            || std::io::Error::other("object is being rewritten too fast to hash").into(),
            |(_, e)| e,
        ))
    }

    async fn hash_segments(
        &self,
        segments: &[SegRef],
        pace: &ReadLimit,
        slow_too: bool,
    ) -> Result<String> {
        let remote = self.inner.tier().remote_reader.filter(|_| slow_too);
        let mut hasher = Sha256::new();
        for s in segments.iter().filter(|s| s.size > 0) {
            let mut bytes = match (&s.remote, &remote) {
                (None, _) => self.inner.segments.read(&s.id, 0, s.size).await?,
                (Some(at), Some(reader)) => reader.read(&s.id, at, 0, s.size).await?,
                (Some(_), None) => return Err(ObjectError::SlowTierUnavailable),
            };
            while let Some(chunk) = bytes.try_next().await? {
                pace.take(chunk.len() as u64).await;
                hasher.update(&chunk);
            }
        }
        Ok(hex(&hasher.finalize()))
    }
}
