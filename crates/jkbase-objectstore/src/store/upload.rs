use super::error::{ObjectError, Result};
use super::ids::hex;
use crate::segments::SegmentWriter;
use md5::{Digest, Md5};
use sha2::Sha256;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Per-idle-read timeout for put_object / upload_part (slow-loris guard).
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Floor on a single upload body's total wall-clock budget. A tiny upload can't
/// camp a connection longer than this (the per-read idle timeout is the finer
/// slow-loris guard); larger uploads get proportionally more (see below).
pub(super) const MIN_UPLOAD_DEADLINE: Duration = Duration::from_secs(3600);

/// Throughput floor used to size a large upload's total budget: the deadline is
/// `declared_bytes / MIN_UPLOAD_RATE`, floored at `MIN_UPLOAD_DEADLINE`. Set low
/// (1 MiB/s) so a genuinely slow link can still complete a near-quota single PUT,
/// while a connection that delivers nothing is still bounded. (Huge objects should
/// use multipart, but a single large PUT over a slow link is now allowed.)
pub(super) const MIN_UPLOAD_RATE: u64 = 1024 * 1024;

/// Absolute CEILING on a single upload body's total budget. The size-aware deadline
/// scales with the declared length, which the front-end only bounds by the (possibly
/// very large) byte quota — so without this ceiling a large-quota tenant could
/// declare a huge length and hold a connection open for days/years by trickling one
/// byte per `IDLE_TIMEOUT`. 6h covers a full default-quota (16 GiB) single PUT at the
/// floor rate (~4.6h); larger objects must use multipart. The index's
/// `PENDING_ORPHAN_AGE` must stay above this.
pub(super) const MAX_UPLOAD_DEADLINE: Duration = Duration::from_secs(6 * 3600);

/// Total wall-clock budget for one upload body of `declared_len` (the declared
/// Content-Length / decoded length), clamped to `[MIN_UPLOAD_DEADLINE,
/// MAX_UPLOAD_DEADLINE]`. `None` (length unknown) uses the floor. Combined with
/// [`IDLE_TIMEOUT`] per read, this bounds both per-read stalls and total connection
/// hold while scaling the budget to the work.
pub(super) fn upload_deadline(declared_len: Option<u64>) -> Duration {
    match declared_len {
        Some(n) => {
            Duration::from_secs(n / MIN_UPLOAD_RATE).clamp(MIN_UPLOAD_DEADLINE, MAX_UPLOAD_DEADLINE)
        }
        None => MIN_UPLOAD_DEADLINE,
    }
}

/// Shared write loop for `put_object` and `upload_part`. Streams `reader` into `w`,
/// enforcing the per-read idle timeout and the total upload deadline, computing MD5
/// (etag) and SHA-256 (content binding) as it goes, and commits the segment only once
/// the body is complete and verified. Returns `(size, raw_md5)`.
pub(super) async fn write_stream<R: AsyncRead + Unpin>(
    mut w: Box<dyn SegmentWriter>,
    reader: &mut R,
    expected_sha256: Option<&str>,
    declared_len: Option<u64>,
) -> Result<(u64, Vec<u8>)> {
    let mut md5_hasher: Md5 = Md5::new();
    let mut sha_hasher: Sha256 = Sha256::new();
    let mut size = 0u64;
    let deadline = Instant::now() + upload_deadline(declared_len);

    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err(ObjectError::Timeout("total upload time exceeded".into()));
        }
        let n = match tokio::time::timeout(IDLE_TIMEOUT, reader.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err(ObjectError::Timeout("idle read timeout".into())),
        };
        if n == 0 {
            break;
        }
        md5_hasher.update(&buf[..n]);
        sha_hasher.update(&buf[..n]);
        w.write(&buf[..n]).await?;
        size += n as u64;
    }

    if let Some(exp) = expected_sha256 {
        let actual = hex(&sha_hasher.finalize());
        if actual != exp.to_lowercase() {
            return Err(ObjectError::ContentSha256Mismatch);
        }
    }
    w.commit().await?;
    Ok((size, md5_hasher.finalize().to_vec()))
}
